//! Streamable HTTP front end (MCP 2025-03-26 and later).
//!
//! One daemon serves every harness: each `initialize` opens a gateway session
//! with its own categories, surface and prompt channel, and all sessions share
//! one [`Hub`], so the KiCad, REA, Jules and LinkedIn servers run once instead
//! of once per harness window.
//!
//! - `POST /mcp`: one JSON-RPC message. Requests get an `application/json`
//!   reply; notifications and client responses get `202 Accepted`.
//! - `GET /mcp`: SSE stream of this session's notifications (`list_changed`).
//! - `DELETE /mcp`: ends the session.
//!
//! Per-session settings come from the URL, e.g. `/mcp?client=claude`; see
//! [`SessionQuery`]. Unset ones follow the same rules as `--client` over stdio.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rdr_mcp::{Hub, McpGateway, SessionConfig};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{RwLock, broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub const DEFAULT_ADDR: &str = "127.0.0.1:4100";
const SESSION_HEADER: &str = "mcp-session-id";
/// Sessions idle this long (and with no open event stream) are dropped; the
/// client gets 404 and re-initializes. Headless runs (`claude -p`) never send
/// DELETE, so this is what clears them. `LAYA_MCP_SESSION_IDLE_SECS` overrides.
const DEFAULT_IDLE: Duration = Duration::from_secs(2 * 3600);
const MAX_SESSIONS: usize = 256;

/// Per-session settings from the query string. Unset fields fall back to the
/// stdio rules: profile from `mcp_mode`, surface by client, prompt channel by
/// client (OpenCode by `workspace`).
#[derive(Debug, Default, Deserialize)]
pub struct SessionQuery {
    client: Option<String>,
    /// `meta` or `full`.
    surface: Option<String>,
    profile: Option<String>,
    categories: Option<String>,
    workspace: Option<String>,
    /// Explicit prompt channel path; wins over the per-client default.
    prompt: Option<String>,
}

fn session_config(q: &SessionQuery) -> SessionConfig {
    let client = q.client.clone().filter(|c| !c.is_empty()).unwrap_or_else(|| "unknown".to_string());
    let (profile, dynamic) = match &q.profile {
        Some(p) => (Some(p.clone()), false),
        None => match crate::pinned_profile() {
            Some(p) => (Some(p), false),
            None => (Some("full".to_string()), true),
        },
    };
    let meta = match q.surface.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("meta") => true,
        Some("full") => false,
        _ => crate::default_meta(&client),
    };
    let prompt_path = q.prompt.clone().unwrap_or_else(|| {
        let workspace = q.workspace.as_deref().map(std::path::Path::new);
        crate::prompt_channel(&client, workspace).to_string_lossy().into_owned()
    });
    SessionConfig {
        client: Some(client),
        profile,
        categories: q.categories.clone(),
        dynamic,
        prompt_path,
        meta,
    }
}

struct Session {
    gateway: Arc<McpGateway>,
    /// This session's notifications, fanned out to its open GET streams.
    events: broadcast::Sender<String>,
    last_seen: std::sync::Mutex<Instant>,
    /// Relay and prompt watcher; aborted when the session is dropped, which
    /// also closes the gateway's notifier and ends its child-change forwarder.
    tasks: Vec<JoinHandle<()>>,
}

impl Session {
    fn touch(&self) {
        *self.last_seen.lock().unwrap() = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last_seen.lock().unwrap().elapsed()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

#[derive(Clone)]
struct App {
    hub: Arc<Hub>,
    sessions: Arc<RwLock<HashMap<String, Arc<Session>>>>,
}

impl App {
    async fn open_session(&self, q: &SessionQuery) -> Option<(String, Arc<Session>)> {
        {
            // At the cap, make room by dropping the longest-idle session
            // without an open stream rather than refusing a new harness.
            let mut sessions = self.sessions.write().await;
            if sessions.len() >= MAX_SESSIONS {
                let victim = sessions
                    .iter()
                    .filter(|(_, s)| s.events.receiver_count() == 0)
                    .max_by_key(|(_, s)| s.idle_for())
                    .map(|(id, _)| id.clone());
                match victim {
                    Some(id) => {
                        info!(session = %id, "MCP session limit reached; evicting longest-idle session");
                        sessions.remove(&id);
                    }
                    None => return None,
                }
            }
        }
        let config = session_config(q);
        let client = config.client.clone().unwrap_or_default();
        let (meta, profile) = (config.meta, config.profile.clone());
        if config.dynamic {
            crate::ensure_prompt_dir();
        }
        let (tx, mut rx) = mpsc::channel::<String>(256);
        let gateway = Arc::new(McpGateway::session(Arc::clone(&self.hub), config, Some(tx)));
        let (events, _) = broadcast::channel(64);
        let relay = {
            let events = events.clone();
            tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    let _ = events.send(msg);
                }
            })
        };
        let mut tasks = vec![relay];
        tasks.extend(gateway.start_dynamic_watcher());
        let id = format!("{:032x}", rand::random::<u128>());
        let session = Arc::new(Session {
            gateway,
            events,
            last_seen: std::sync::Mutex::new(Instant::now()),
            tasks,
        });
        self.sessions.write().await.insert(id.clone(), Arc::clone(&session));
        info!(session = %id, client = %client, meta, profile = ?profile, "MCP session opened");
        Some((id, session))
    }

    /// The session named by `Mcp-Session-Id`: 400 without the header, 404 for
    /// an unknown or expired id (the client then re-initializes).
    async fn session(&self, headers: &HeaderMap) -> Result<Arc<Session>, Response> {
        let Some(id) = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()) else {
            return Err(rpc_error(StatusCode::BAD_REQUEST, -32600, "Missing Mcp-Session-Id header; send initialize first"));
        };
        match self.sessions.read().await.get(id) {
            Some(s) => {
                s.touch();
                Ok(Arc::clone(s))
            }
            None => Err(rpc_error(StatusCode::NOT_FOUND, -32001, "Session not found; re-initialize")),
        }
    }
}

fn rpc_error(status: StatusCode, code: i64, message: &str) -> Response {
    let body = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": code, "message": message } });
    (status, Json(body)).into_response()
}

fn json_reply(body: String, session_id: Option<&str>) -> Response {
    let mut resp = ([(header::CONTENT_TYPE, "application/json")], body).into_response();
    if let Some(id) = session_id.and_then(|id| HeaderValue::from_str(id).ok()) {
        resp.headers_mut().insert(SESSION_HEADER, id);
    }
    resp
}

/// DNS-rebinding guard (required by the transport spec): a browser page on
/// another origin must not reach a localhost tool server. Harnesses send no
/// `Origin`, or a loopback one.
fn foreign_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let host = origin.split("://").nth(1).unwrap_or(origin);
    let host = host.split('/').next().unwrap_or(host);
    let host = if host.starts_with('[') {
        host.split(']').next().map(|h| format!("{h}]")).unwrap_or_default()
    } else {
        host.split(':').next().unwrap_or(host).to_string()
    };
    !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

async fn post_mcp(State(app): State<App>, Query(q): Query<SessionQuery>, headers: HeaderMap, body: Bytes) -> Response {
    if foreign_origin(&headers) {
        return rpc_error(StatusCode::FORBIDDEN, -32600, "Origin not allowed");
    }
    let Ok(text) = std::str::from_utf8(&body) else {
        return rpc_error(StatusCode::BAD_REQUEST, -32700, "Body is not UTF-8");
    };
    let msg: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return rpc_error(StatusCode::BAD_REQUEST, -32700, &format!("Parse error: {e}")),
    };
    if msg.is_array() {
        return rpc_error(StatusCode::BAD_REQUEST, -32600, "JSON-RPC batches are not supported");
    }
    let method = msg.get("method").and_then(Value::as_str);

    if method == Some("initialize") {
        let Some((id, session)) = app.open_session(&q).await else {
            warn!("MCP session limit reached; refusing initialize");
            return rpc_error(StatusCode::SERVICE_UNAVAILABLE, -32000, "Too many MCP sessions");
        };
        return match session.gateway.handle_line(text).await {
            Some(reply) => json_reply(reply, Some(&id)),
            None => StatusCode::ACCEPTED.into_response(),
        };
    }

    let session = match app.session(&headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    // A client response (no method) or a notification (no id): nothing to
    // send back. Notifications still reach the gateway, off the request path.
    if method.is_none() || msg.get("id").is_none() {
        if method.is_some() {
            let gateway = Arc::clone(&session.gateway);
            let line = text.to_string();
            tokio::spawn(async move {
                gateway.handle_line(&line).await;
            });
        }
        return StatusCode::ACCEPTED.into_response();
    }
    match session.gateway.handle_line(text).await {
        Some(reply) => json_reply(reply, None),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn get_mcp(State(app): State<App>, headers: HeaderMap) -> Response {
    if foreign_origin(&headers) {
        return rpc_error(StatusCode::FORBIDDEN, -32600, "Origin not allowed");
    }
    let accepts_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/event-stream"));
    if !accepts_sse {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let session = match app.session(&headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    // Holds only the receiver: deleting the session closes the stream.
    let rx = session.events.subscribe();
    drop(session);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(msg) => return Some((Ok::<_, Infallible>(Event::default().event("message").data(msg)), rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

async fn delete_mcp(State(app): State<App>, headers: HeaderMap) -> Response {
    let Some(id) = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match app.sessions.write().await.remove(id) {
        Some(s) => {
            info!(session = %id, client = ?s.gateway.config().client, "MCP session closed by client");
            StatusCode::NO_CONTENT.into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn health(State(app): State<App>) -> Json<Value> {
    let sessions = app.sessions.read().await;
    let mut clients: Vec<Value> = sessions
        .values()
        .map(|s| {
            let c = s.gateway.config();
            json!({
                "client": c.client,
                "surface": if c.meta { "meta" } else { "full" },
                "idle_secs": s.idle_for().as_secs(),
                "streams": s.events.receiver_count(),
            })
        })
        .collect();
    clients.sort_by_key(|c| c["client"].as_str().unwrap_or_default().to_string());
    Json(json!({ "status": "ok", "sessions": sessions.len(), "clients": clients }))
}

/// Drops sessions idle past the limit that have no open event stream.
fn spawn_reaper(app: App) {
    let idle = std::env::var("LAYA_MCP_SESSION_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(DEFAULT_IDLE, Duration::from_secs);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        loop {
            tick.tick().await;
            app.sessions.write().await.retain(|id, s| {
                let keep = s.events.receiver_count() > 0 || s.idle_for() < idle;
                if !keep {
                    info!(session = %id, client = ?s.gateway.config().client, "MCP session expired");
                }
                keep
            });
        }
    });
}

pub async fn serve(addr: &str) -> Result<(), Box<dyn std::error::Error>> {
    let app = App {
        hub: Hub::new(),
        sessions: Arc::new(RwLock::new(HashMap::new())),
    };
    spawn_reaper(app.clone());
    let router = Router::new()
        .route("/mcp", post(post_mcp).get(get_mcp).delete(delete_mcp))
        .route("/health", get(health))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("rdr-mcp-server: Streamable HTTP on http://{addr}/mcp");
    axum::serve(listener, router).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::ORIGIN, HeaderValue::from_str(v).unwrap());
        h
    }

    #[test]
    fn only_loopback_origins_pass() {
        assert!(!foreign_origin(&HeaderMap::new()));
        assert!(!foreign_origin(&origin("http://localhost:3000")));
        assert!(!foreign_origin(&origin("http://127.0.0.1")));
        assert!(!foreign_origin(&origin("http://[::1]:8080")));
        assert!(foreign_origin(&origin("https://evil.example")));
        assert!(foreign_origin(&origin("http://localhost.evil.example")));
        assert!(foreign_origin(&origin("null")));
    }

    #[test]
    fn query_overrides_and_client_defaults() {
        let q = |s: &str| -> SessionQuery { serde_json::from_str(s).unwrap() };
        let agy = session_config(&q(r#"{"client":"agy","profile":"pcb"}"#));
        assert!(agy.meta && !agy.dynamic);
        assert_eq!(agy.profile.as_deref(), Some("pcb"));
        let claude = session_config(&q(r#"{"client":"claude","profile":"full","surface":"meta"}"#));
        assert!(claude.meta);
        assert!(claude.prompt_path.ends_with("claude.prompt"));
        let oc = session_config(&q(r#"{"client":"opencode","profile":"full","workspace":"/nonexistent/ws"}"#));
        assert!(oc.prompt_path.ends_with("_nonexistent_ws.prompt"), "{}", oc.prompt_path);
    }

    #[test]
    fn prompt_channel_follows_the_client_name_and_stays_in_its_directory() {
        let path = |client: &str| crate::prompt_channel(client, None);
        assert!(path("pi").ends_with("pi.prompt"));
        assert!(path("my-tool").ends_with("my-tool.prompt"));
        assert_eq!(path("../../etc/passwd"), std::path::Path::new("/tmp/rdr_prompts/etcpasswd.prompt"));
        assert!(path("").ends_with("agy.prompt"));
    }
}
