use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast, mpsc};
use tracing::{info, warn};

use crate::catalog::kicad::kicad_tool_server;
use crate::downstream::ChildMcpClient;
use crate::gating::{
    filter_tools_by_prompt, get_tools_for_categories, kicad_tool_allowed, record_route_activation,
};
use crate::meta;
use crate::predictor::{PrecomputedPredictor, fetch_prediction};
use rdr_agent::tools::{self as agent_tools, ToolError, ToolErrorCode};
use rdr_routing::policy::{RouteOptions, route};
use rdr_types::jsonrpc::{JsonRpcRequest, JsonRpcResponse};

/// Categories the gateway can serve, in the order they are advertised. A
/// prompt-supplied category outside this set is a bug in the gating table, not
/// user input to honour.
const KNOWN_CATEGORIES: [&str; 8] = ["kicad", "kicad_edit", "rea", "jules", "marketing", "cloud", "hub", crate::hyperframes::CATEGORY];

/// Former category names still accepted from clients and env config.
/// `linkedin` became `marketing` when the category grew beyond LinkedIn.
const CATEGORY_ALIASES: [(&str, &str); 1] = [("linkedin", "marketing")];

/// Maps a former category name to its current one; other names pass through.
fn resolve_alias(c: &str) -> &str {
    CATEGORY_ALIASES.iter().find(|(old, _)| *old == c).map_or(c, |(_, new)| *new)
}

/// Categories no profile or prompt implies: each needs an explicit
/// `rdr_filter_tools` request (or `LAYA_MCP_CATEGORIES`), and only while its
/// parent category is inside the ceiling. `kicad_edit` advertises mutating tools.
const EXPLICIT_ONLY: [(&str, &str); 1] = [("kicad_edit", "kicad")];

/// Every category a profile may imply, in a stable order (no explicit-only ones).
fn full_ceiling() -> Vec<String> {
    let mut v: Vec<String> = vec!["core".to_string()];
    v.extend(
        KNOWN_CATEGORIES
            .iter()
            .filter(|c| !EXPLICIT_ONLY.iter().any(|(e, _)| e == *c))
            .map(|c| c.to_string()),
    );
    v
}

fn full_ceiling_with_downstream(downstream: &HashMap<String, Arc<ChildMcpClient>>) -> Vec<String> {
    let mut v = full_ceiling();
    let mut extra: Vec<String> = downstream
        .values()
        .map(|c| c.config.category.clone())
        .filter(|cat| !v.contains(cat) && !EXPLICIT_ONLY.iter().any(|(e, _)| e == cat))
        .collect();
    extra.sort();
    extra.dedup();
    v.extend(extra);
    v
}

/// Sorts and dedups into advertised order. Tool definitions sit at the top of
/// every prompt-cache prefix, so the same set must always render identically.
fn canonical(cats: Vec<String>) -> Vec<String> {
    let mut cats: Vec<String> = cats.into_iter().map(|c| resolve_alias(&c).to_string()).collect();
    let rank = |c: &str| {
        if c == "core" {
            0
        } else {
            KNOWN_CATEGORIES.iter().position(|k| *k == c).map_or(usize::MAX, |i| i + 1)
        }
    };
    cats.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    cats.dedup();
    if !cats.iter().any(|c| c == "core") {
        cats.insert(0, "core".to_string());
    }
    cats
}

/// Whether `cat` may be enabled under `ceiling`. Explicit-only categories pass
/// only when `explicit` and their parent is in the ceiling.
fn within_ceiling(cat: &str, ceiling: &[String], explicit: bool) -> bool {
    if cat == "core" || ceiling.iter().any(|c| c == cat) {
        return true;
    }
    explicit
        && EXPLICIT_ONLY
            .iter()
            .any(|(e, parent)| *e == cat && ceiling.iter().any(|c| c == parent))
}

/// Protocol revisions this server speaks; it uses only tools and
/// `notifications/tools/list_changed`, which none of them changed.
/// agy, Claude Code and OpenCode all request `2025-11-25`.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Echoes the client's protocol version when supported, else the oldest one,
/// which every client still accepts.
fn negotiate_protocol(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| PROTOCOL_VERSIONS.iter().find(|v| **v == r).copied())
        .unwrap_or("2024-11-05")
}

/// Appends each client's `initialize` capabilities to
/// `LAYA_MCP_CLIENT_LOG` (default `/tmp/rdr_mcp_clients.jsonl`), to see which
/// clients actually support `listChanged`, sampling or roots before building on them.
fn log_client_hello(params: Option<&Value>, client: Option<&str>) {
    let path = std::env::var("LAYA_MCP_CLIENT_LOG").unwrap_or_else(|_| "/tmp/rdr_mcp_clients.jsonl".to_string());
    let entry = json!({
        "ts": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "rdr_client": client,
        "protocol_version": params.and_then(|p| p.get("protocolVersion")),
        "client_info": params.and_then(|p| p.get("clientInfo")),
        "capabilities": params.and_then(|p| p.get("capabilities")),
    });
    let caps = params.and_then(|p| p.get("capabilities"));
    let has = |k: &str| caps.and_then(|c| c.get(k)).is_some();
    info!(
        client = ?params.and_then(|p| p.pointer("/clientInfo/name")),
        protocol = ?params.and_then(|p| p.get("protocolVersion")),
        sampling = has("sampling"),
        roots = has("roots"),
        elicitation = has("elicitation"),
        "MCP client initialize"
    );
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}", entry);
    }
}

/// Provider prompt-cache sessions from rdr-proxy's `/cache`, one line each.
/// `None` when the proxy is down or slow, so `rdr_status` never waits on it.
async fn proxy_cache_summary() -> Option<String> {
    let base = std::env::var("LAYA_PROXY_URL").unwrap_or_else(|_| "http://127.0.0.1:4000".to_string());
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(1)).build().ok()?;
    let body: Value = client.get(format!("{base}/cache")).send().await.ok()?.json().await.ok()?;
    let sessions = body.get("sessions")?.as_array()?;
    let mut out = format!("Prompt cache ({} session(s), keepalive {}):", sessions.len(), body["policy"].as_str().unwrap_or("?"));
    for s in sessions.iter().take(5) {
        let left = match s["expires_in_secs"].as_i64() {
            Some(n) if n >= 0 => format!("expires in {}:{:02}", n / 60, n % 60),
            Some(_) => "expired".to_string(),
            None => "no TTL".to_string(),
        };
        let ratio = s["hit_ratio"].as_f64().map(|r| format!(", {:.0}% hit", r * 100.0)).unwrap_or_default();
        let miss = s["last_miss"].as_str().map(|m| format!(", last miss: {m}")).unwrap_or_default();
        out.push_str(&format!(
            "\n- {} {}: {} tokens cached, {}{}{}",
            s["label"].as_str().unwrap_or("?"),
            s["model"].as_str().unwrap_or("?"),
            s["prefix_tokens"].as_u64().unwrap_or(0),
            left,
            ratio,
            miss
        ));
    }
    Some(out)
}

/// Prompt-cache hit rate over the last 7 days from rdr-proxy's `/cache-stats`:
/// overall, then the busiest providers with their top miss reason.
async fn proxy_cache_stats_summary() -> Option<String> {
    let base = std::env::var("LAYA_PROXY_URL").unwrap_or_else(|_| "http://127.0.0.1:4000".to_string());
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(1)).build().ok()?;
    let body: Value = client.get(format!("{base}/cache-stats")).send().await.ok()?.json().await.ok()?;
    let rate = |v: &Value| v["hit_rate"].as_f64().map(|r| format!("{:.0}%", r * 100.0)).unwrap_or_else(|| "n/a".into());
    let overall = &body["overall"];
    let mut out = format!(
        "Cache hit rate, last {} day(s): {} of {} prompt tokens over {} turns",
        body["days"].as_u64().unwrap_or(7),
        rate(overall),
        overall["prompt_tokens"].as_u64().unwrap_or(0),
        overall["turns"].as_u64().unwrap_or(0)
    );
    for p in body["providers"].as_array()?.iter().take(6) {
        let top_miss = p["misses"]
            .as_object()
            .and_then(|m| m.iter().max_by_key(|(_, n)| n.as_u64().unwrap_or(0)))
            .map(|(why, n)| format!(", most misses: {why} x{}", n.as_u64().unwrap_or(0)))
            .unwrap_or_default();
        let unmeasured = match p["unmeasured"].as_u64().unwrap_or(0) {
            0 => String::new(),
            n => format!(", {n} unmeasured"),
        };
        out.push_str(&format!(
            "\n- {}: {} over {} turns{}{}",
            p["provider"].as_str().unwrap_or("?"),
            rate(p),
            p["turns"].as_u64().unwrap_or(0),
            unmeasured,
            top_miss
        ));
    }
    Some(out)
}

/// The free pool from rdr-proxy's `/free-pool`, one line per entry.
/// `None` when the proxy is down or slow, so `rdr_status` never waits on it.
async fn proxy_free_pool_summary() -> Option<String> {
    let base = std::env::var("LAYA_PROXY_URL").unwrap_or_else(|_| "http://127.0.0.1:4000".to_string());
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(1)).build().ok()?;
    let body: Value = client.get(format!("{base}/free-pool")).send().await.ok()?.json().await.ok()?;
    let entries = body.get("pool")?.as_array()?;
    let mut out = format!(
        "Free pool ({}/{} ready, best first):",
        body["ready"].as_u64().unwrap_or(0),
        body["total"].as_u64().unwrap_or(0)
    );
    for e in entries.iter().take(12) {
        let peak = e["peak_minutes_left"].as_u64().map(|m| format!(", peak {m}m left")).unwrap_or_default();
        let busy = match &e["this_hour"] {
            h if h["demoted"].as_bool() == Some(true) => {
                format!(", busy this hour ({:.0}% slow)", h["slow_rate"].as_f64().unwrap_or(0.0) * 100.0)
            }
            _ => String::new(),
        };
        out.push_str(&format!(
            "\n- {} q{} {}{}k: {}{}{}",
            e["id"].as_str().unwrap_or("?"),
            e["quality"].as_u64().unwrap_or(0),
            if e["tools"].as_bool().unwrap_or(false) { "" } else { "chat-only " },
            e["context"].as_u64().unwrap_or(0) / 1000,
            e["state"].as_str().unwrap_or("?"),
            peak,
            busy
        ));
    }
    Some(out)
}

/// Narrow the full category ceiling to the categories implied by a prompt.
fn dynamic_categories(prompt: &str, ceiling: &[String]) -> Vec<String> {
    let mut cats = filter_tools_by_prompt(prompt);
    cats.retain(|c| c == "core" || ceiling.iter().any(|a| a == c));
    if cats.is_empty() {
        cats.push("core".to_string());
    }
    cats.dedup();
    cats
}

/// Per-session settings. A stdio server has one session, read from the
/// environment (`SessionConfig::from_env`); the HTTP daemon builds one per
/// client from its URL, so several harnesses share one process tree.
#[derive(Clone, Debug, Default)]
pub struct SessionConfig {
    /// Harness name (`opencode`, `claude`, `agy`, `pi`), for logs.
    pub client: Option<String>,
    /// `LAYA_MCP_PROFILE`: pcb, rea, jules, media, video, cloud, hub, full, auto, core.
    pub profile: Option<String>,
    /// `LAYA_MCP_CATEGORIES`: explicit comma list or `all`; wins over the profile.
    pub categories: Option<String>,
    /// `LAYA_MCP_DYNAMIC=1`: the prompt file grows categories; `rdr_dispatch`
    /// is hidden from the category surface, `rdr_filter_tools` is kept.
    pub dynamic: bool,
    /// `LAYA_ACTIVE_PROMPT`: the prompt channel the proxy writes for this client.
    pub prompt_path: String,
    /// `LAYA_MCP_SURFACE=meta`: the fixed search/describe/call surface.
    pub meta: bool,
}

impl SessionConfig {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        Self {
            client: var("LAYA_CLIENT").filter(|v| !v.is_empty()),
            profile: var("LAYA_MCP_PROFILE"),
            categories: var("LAYA_MCP_CATEGORIES"),
            dynamic: var("LAYA_MCP_DYNAMIC").as_deref() == Some("1"),
            prompt_path: var("LAYA_ACTIVE_PROMPT").unwrap_or_else(|| "/tmp/rdr_active_prompt.txt".to_string()),
            meta: meta::enabled(),
        }
    }
}

/// State every session shares: the downstream children (one process each, no
/// matter how many clients), their last good tool lists, and which server
/// owns each tool name.
pub struct Hub {
    downstream: HashMap<String, Arc<ChildMcpClient>>,
    /// Each child's last successful tool list, served while a refetch is slow
    /// so a lagging child does not drop out of (and rewrite) the tools block.
    last_good: Arc<RwLock<HashMap<String, Vec<Value>>>>,
    tool_map: Arc<RwLock<HashMap<String, String>>>,
    /// Server id of each child announcing `tools/list_changed`.
    tools_changed: broadcast::Sender<String>,
}

pub struct McpGateway {
    hub: Arc<Hub>,
    config: SessionConfig,
    active_categories: Arc<RwLock<Option<Vec<String>>>>,
    notif_tx: Option<mpsc::Sender<String>>,
    /// Every downstream tool name this session has advertised. A call to a
    /// gated tool must be in here, not merely guessable.
    advertised: Arc<RwLock<HashSet<String>>>,
}

/// How long `tools/list` waits for children before serving what it has.
const CHILD_LIST_BUDGET: std::time::Duration = std::time::Duration::from_millis(3500);

impl Hub {
    pub fn new() -> Arc<Self> {
        let downstream = downstream_children();
        let (tools_changed, _) = broadcast::channel(64);
        // Children report on an mpsc (set once per child); fan it out to
        // every session.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (tx, mut rx) = mpsc::channel::<String>(16);
            for client in downstream.values() {
                client.set_tools_changed(tx.clone());
            }
            let out = tools_changed.clone();
            rt.spawn(async move {
                while let Some(server) = rx.recv().await {
                    let _ = out.send(server);
                }
            });
        }
        Arc::new(Self {
            downstream,
            last_good: Arc::new(RwLock::new(HashMap::new())),
            tool_map: Arc::new(RwLock::new(HashMap::new())),
            tools_changed,
        })
    }
}

impl McpGateway {
    pub fn new() -> Self {
        Self::new_with_notifier_opt(None)
    }

    pub fn new_with_notifier(tx: mpsc::Sender<String>) -> Self {
        Self::new_with_notifier_opt(Some(tx))
    }

    fn new_with_notifier_opt(notif_tx: Option<mpsc::Sender<String>>) -> Self {
        Self::session(Hub::new(), SessionConfig::from_env(), notif_tx)
    }

    /// A session over a shared hub. Notifications for this client go to `notif_tx`.
    pub fn session(hub: Arc<Hub>, config: SessionConfig, notif_tx: Option<mpsc::Sender<String>>) -> Self {
        let active_categories = Arc::new(RwLock::new(None));
        if let (Some(client_tx), Ok(rt)) = (notif_tx.clone(), tokio::runtime::Handle::try_current()) {
            Self::forward_child_tool_changes(&hub, &active_categories, config.meta, client_tx, &rt);
        }
        Self {
            hub,
            config,
            active_categories,
            notif_tx,
            advertised: Arc::new(RwLock::new(HashSet::new())),
        }
    }

    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    /// Relays a child's `tools/list_changed` to the client when that child's
    /// category may be advertised, so a child gaining or losing tools reaches
    /// the client without a restart.
    fn forward_child_tool_changes(
        hub: &Arc<Hub>,
        active: &Arc<RwLock<Option<Vec<String>>>>,
        meta_surface: bool,
        client_tx: mpsc::Sender<String>,
        rt: &tokio::runtime::Handle,
    ) {
        let mut rx = hub.tools_changed.subscribe();
        let categories: HashMap<String, String> = hub
            .downstream
            .iter()
            .map(|(id, c)| (id.clone(), c.config.category.clone()))
            .collect();
        let active = Arc::clone(active);
        rt.spawn(async move {
            loop {
                let server = tokio::select! {
                    // The session is gone (stdio EOF, HTTP DELETE or expiry).
                    _ = client_tx.closed() => break,
                    msg = rx.recv() => match msg {
                        Ok(server) => server,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                };
                let category = categories.get(&server).cloned().unwrap_or_default();
                // Without a runtime override the floor decides; re-listing is cheap.
                let advertised = active
                    .read()
                    .await
                    .as_ref()
                    .is_none_or(|cats| cats.iter().any(|c| *c == category || c.starts_with(&format!("{category}_"))));
                info!(server = %server, advertised, "downstream tools changed");
                if advertised && !meta_surface {
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/tools/list_changed",
                        "params": {}
                    })
                    .to_string();
                    let _ = client_tx.try_send(notif);
                }
            }
        });
    }

    /// Test-only accessor for the fallback dispatcher.
    ///
    /// Exposed under `#[doc(hidden)]` rather than widening production
    /// visibility, so integration tests can pin the "no fail-open verdict"
    /// contract without making this a supported public API.
    #[doc(hidden)]
    pub async fn call_fallback_tool_for_test(&self, name: &str, args: &Value) -> Option<Value> {
        self.dispatch_fallback_tool(name, args).await
    }

    /// Test-only accessor for the built-in dispatcher.
    ///
    /// This runs FIRST in `handle_request`, before any downstream server is
    /// consulted, so a fabricated entry here shadows the real tool entirely.
    #[doc(hidden)]
    pub async fn call_builtin_tool_for_test(&self, name: &str, args: &Value) -> Option<Value> {
        self.dispatch_builtin_tool(name, args).await
    }

    /// Test-only view of the configured downstream processes.
    ///
    /// Used to prove no Python child server is spawned. Returns
    /// `(id, command, args)` for each configured server.
    #[doc(hidden)]
    pub fn downstream_processes_for_test(&self) -> Vec<(String, String, Vec<String>)> {
        self.hub.downstream
            .values()
            .map(|client| {
                (
                    client.config.id.clone(),
                    client.config.command.clone(),
                    client.config.args.clone(),
                )
            })
            .collect()
    }

    pub async fn resolve_active_categories(&self, prompt_param: Option<&str>) -> Vec<String> {
        let mut source = "core_default";
        let mut resolved_prompt = None;

        // The profile (or explicit categories) defines the ALLOWED category set.
        // A prompt may narrow within that set, never widen beyond it.
        //
        // An *unconfigured* gateway (no LAYA_MCP_PROFILE / no
        // LAYA_MCP_CATEGORIES / no runtime override) is a special case: its
        // ceiling is the full known set so that a prompt can actually select a
        // category. Without this the ceiling was `["core"]` and every category
        // was unreachable, which made `tools/list` with a "jules" prompt return
        // only the 6 rdr_* meta tools. An explicitly configured ceiling still
        // wins, so test_mcp_profile_ceiling.rs keeps holding.
        let allowed = self.resolve_profile_categories().await;

        let prompt_cats = if let Some(p) = prompt_param {
            if !p.trim().is_empty() {
                source = "prompt_param";
                resolved_prompt = Some(p.to_string());
                filter_tools_by_prompt(p)
            } else {
                vec![]
            }
        } else {
            vec![]
        };
        let prompt_cats = if prompt_cats.is_empty() {
            self.resolve_prompt_file_categories().await
        } else {
            prompt_cats
        };
        if !prompt_cats.is_empty() && resolved_prompt.is_none() {
            source = "prompt_file";
        }

        // A runtime override (dynamic watcher / rdr_dispatch / rdr_filter_tools)
        // is the advertised set: it only grows, so without an explicit prompt
        // param a tools/list must not narrow it again from a stale prompt file.
        // Shrinking the list would rewrite the tools block and cost every
        // client a full prompt-cache miss.
        let runtime_override = self.active_categories.read().await.clone();
        if let (Some(cats), None) = (&runtime_override, &resolved_prompt) {
            return self.finalize_categories(cats.clone(), "runtime_override").await;
        }
        // Without an override the floor applies: the profile baseline for a
        // narrow profile, but only `core` for full/auto/unconfigured, whose
        // ceiling (hundreds of tools) would swamp a client's first turn.
        let floor = self.profile_floor().await;

        let cats = if prompt_cats.is_empty() {
            if runtime_override.is_some() {
                allowed
            } else {
                floor
            }
        } else {
            // Intersect the prompt with the ceiling. `core` is always the
            // floor, plus whatever the profile allows AND the prompt matched.
            //
            // The ceiling is authoritative: an explicit LAYA_MCP_PROFILE /
            // LAYA_MCP_CATEGORIES must never be widened by prompt text. See
            // tests/test_mcp_profile_ceiling.rs, which pins that regression.
            let mut narrowed: Vec<String> = prompt_cats
                .into_iter()
                .filter(|c| c == "core" || allowed.iter().any(|a| a == c))
                .collect();
            if narrowed.is_empty() {
                narrowed.push("core".to_string());
            }
            // Never shrink below the profile's own baseline: a prompt that
            // matches nothing profile-specific must not strip kicad from pcb.
            let prompt_hit_profile_cat = narrowed
                .iter()
                .any(|c| c != "core" && allowed.iter().any(|a| a == c));
            if !prompt_hit_profile_cat {
                narrowed = if runtime_override.is_some() { allowed } else { floor };
                source = "profile_floor";
            }
            narrowed
        };

        let _ = resolved_prompt;
        let cats = self.finalize_categories(cats, source).await;
        cats
    }

    fn full_ceiling(&self) -> Vec<String> {
        full_ceiling_with_downstream(&self.hub.downstream)
    }

    fn is_known_category(&self, c: &str) -> bool {
        let c = resolve_alias(c);
        c == "core"
            || KNOWN_CATEGORIES.contains(&c)
            || self.hub.downstream.values().any(|cl| cl.config.category == c)
    }

    /// Category ceiling implied by LAYA_MCP_CATEGORIES / LAYA_MCP_PROFILE.
    /// Ignores runtime `active_categories`; used by the dynamic watcher.
    async fn profile_ceiling(&self) -> Vec<String> {
        if let Some(cats_str) = &self.config.categories {
            let trimmed = cats_str.trim();
            if trimmed.eq_ignore_ascii_case("all") {
                return self.full_ceiling();
            }
            if !trimmed.is_empty() {
                let list: Vec<String> = trimmed
                    .split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !list.is_empty() {
                    return list;
                }
            }
            return vec!["core".to_string()];
        }
        if let Some(prof) = &self.config.profile {
            let p = prof.trim().to_lowercase();
            return match p.as_str() {
                "pcb" => vec!["core".to_string(), "kicad".to_string()],
                "rea" => vec!["core".to_string(), "rea".to_string()],
                "jules" => vec!["core".to_string(), "jules".to_string()],
                "media" => vec!["core".to_string(), "marketing".to_string()],
                crate::hyperframes::CATEGORY => vec!["core".to_string(), crate::hyperframes::CATEGORY.to_string()],
                "cloud" => vec!["core".to_string(), "cloud".to_string()],
                "hub" => vec!["core".to_string(), "hub".to_string()],
                "full" | "auto" => self.full_ceiling(),
                "core" => vec!["core".to_string()],
                custom => {
                    let mut v = vec!["core".to_string()];
                    if self.hub.downstream.values().any(|c| c.config.category == custom) {
                        v.push(custom.to_string());
                    }
                    v
                }
            };
        }
        // No profile and no explicit categories: this is the unconfigured
        // default that every client (claude, pi, agy, opencode) hits. Returning
        // `["core"]` here made the whole gating table inert -- `tools/list`
        // with a "jules" prompt still returned only the 6 rdr_* meta tools, so
        // category tools looked broken. The prompt is the narrowing signal, so
        // the default ceiling must be everything and let it narrow down.
        self.full_ceiling()
    }

    /// Category set currently in force. Runtime overrides win over the ceiling.
    async fn resolve_profile_categories(&self) -> Vec<String> {
        {
            let guard = self.active_categories.read().await;
            if let Some(c) = guard.as_ref() {
                return c.clone();
            }
        }
        self.profile_ceiling().await
    }

    /// Start the automatic prompt watcher when dynamic mode is enabled.
    pub fn start_dynamic_watcher(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        if !self.config.dynamic {
            return None;
        }
        let this = Arc::clone(self);
        Some(tokio::spawn(async move { this.dynamic_loop().await }))
    }

    async fn dynamic_loop(self: Arc<Self>) {
        let path = self.config.prompt_path.clone();
        let mut last = None;
        if let Ok(meta) = tokio::fs::metadata(&path).await {
            let modified = meta.modified().ok();
            last = modified;
            // Only trust the prompt file at startup if a launcher wrote it just
            // before spawning us; an old prompt must not choose the first tools.
            let fresh = modified
                .and_then(|m| m.elapsed().ok())
                .map(|elapsed| elapsed < std::time::Duration::from_secs(10))
                .unwrap_or(false);
            if fresh {
                if let Ok(prompt) = tokio::fs::read_to_string(&path).await {
                    self.apply_dynamic_prompt(&prompt).await;
                }
            }
        }
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            let stamp = meta.modified().ok();
            if stamp == last {
                continue;
            }
            last = stamp;
            if let Ok(prompt) = tokio::fs::read_to_string(&path).await {
                self.apply_dynamic_prompt(&prompt).await;
            }
        }
    }

    /// Adds the prompt's categories to the advertised set. Never removes any:
    /// a conversation that touched PCB work keeps its KiCad tools, so switching
    /// topics does not rewrite the tools block (and the prompt cache with it).
    async fn apply_dynamic_prompt(&self, prompt: &str) {
        let ceiling = self.profile_ceiling().await;
        let (cats, changed) = self.grow_categories(dynamic_categories(prompt, &ceiling), false, false).await;
        if changed {
            record_route_activation("dynamic_prompt", &cats, Some(prompt));
            info!(categories = ?cats, "dynamic MCP categories grew");
        }
    }

    async fn resolve_prompt_file_categories(&self) -> Vec<String> {
        let path = self.config.prompt_path.clone();
        if let Ok(meta) = tokio::fs::metadata(&path).await {
            if let Ok(modified) = meta.modified() {
                if let Ok(elapsed) = modified.elapsed() {
                    if elapsed < std::time::Duration::from_secs(600) {
                        if let Ok(p) = tokio::fs::read_to_string(&path).await {
                            if !p.trim().is_empty() {
                                return filter_tools_by_prompt(&p);
                            }
                        }
                    }
                }
            }
        }
        vec![]
    }

    async fn finalize_categories(&self, cats: Vec<String>, source: &str) -> Vec<String> {
        let cats = canonical(cats);
        record_route_activation(source, &cats, None);
        cats
    }

    /// Smallest set advertised without a runtime override.
    async fn profile_floor(&self) -> Vec<String> {
        let profile = self.config.profile.as_deref().unwrap_or_default().trim().to_lowercase();
        let explicit = self.config.categories.as_deref().is_some_and(|v| !v.trim().is_empty());
        if !explicit && (profile.is_empty() || profile == "full" || profile == "auto") {
            return vec!["core".to_string()];
        }
        self.profile_ceiling().await
    }

    /// Adds categories to the runtime set (or replaces it when `replace`),
    /// clamped to the ceiling. Returns the set now in force and whether it changed;
    /// `notifications/tools/list_changed` goes out only on a change.
    async fn grow_categories(&self, add: Vec<String>, explicit: bool, replace: bool) -> (Vec<String>, bool) {
        let ceiling = self.profile_ceiling().await;
        let add: Vec<String> = add
            .into_iter()
            .map(|c| c.trim().to_lowercase())
            .flat_map(|c| if c == "all" { ceiling.clone() } else { vec![c] })
            .filter(|c| self.is_known_category(c) && within_ceiling(c, &ceiling, explicit))
            .collect();
        let changed = {
            let mut guard = self.active_categories.write().await;
            let base = match (&*guard, replace) {
                (Some(cur), false) => cur.clone(),
                _ => self.profile_floor().await,
            };
            let next = canonical(base.into_iter().chain(add).collect());
            let changed = guard.as_ref() != Some(&next);
            if changed {
                info!(from = ?guard.as_ref(), to = ?next, explicit, replace, "MCP categories changed; sending tools/list_changed");
            } else {
                tracing::debug!(categories = ?next, "MCP categories unchanged; no tools/list_changed");
            }
            *guard = Some(next);
            changed
        };
        if changed {
            self.notify_tools_changed();
        }
        let current = self.active_categories.read().await.clone().unwrap_or_default();
        (current, changed)
    }

    fn notify_tools_changed(&self) {
        // The meta surface never changes its list; categories only gate calls.
        if self.config.meta {
            return;
        }
        if let Some(tx) = &self.notif_tx {
            let notif = json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
                "params": {}
            })
            .to_string();
            if tx.try_send(notif).is_err() {
                warn!("tools/list_changed dropped: notification channel full or closed");
            }
        }
    }

    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let req = match serde_json::from_str::<JsonRpcRequest>(line) {
            Ok(r) => r,
            Err(e) => {
                let err_resp = JsonRpcResponse::err(None, -32700, format!("Parse error: {}", e));
                return serde_json::to_string(&err_resp).ok();
            }
        };

        let resp = self.handle_request(req).await;
        resp.and_then(|r| serde_json::to_string(&r).ok())
    }

    pub async fn handle_request(&self, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
        let id = req.id;
        match req.method.as_str() {
            "initialize" => {
                let params = req.params.as_ref();
                let requested = params.and_then(|p| p.get("protocolVersion")).and_then(|v| v.as_str());
                log_client_hello(params, self.config.client.as_deref());
                Some(JsonRpcResponse::ok(
                    id,
                    json!({
                        "protocolVersion": negotiate_protocol(requested),
                        "capabilities": {
                            "tools": { "listChanged": true }
                        },
                        "serverInfo": {
                            "name": "rdr-native-rust-mcp",
                            "version": "1.0.0"
                        }
                    }),
                ))
            }
            "notifications/initialized" | "initialized" => None,
            "tools/list" if self.config.meta => Some(JsonRpcResponse::ok(id, json!({ "tools": meta_surface_tools() }))),
            "tools/list" => {
                let prompt_param = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("prompt").or_else(|| p.get("filter")))
                    .and_then(|v| v.as_str());

                let categories = self.resolve_active_categories(prompt_param).await;
                let base_val = get_tools_for_categories(&categories);
                let mut tools = base_val
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .cloned()
                    .unwrap_or_default();
                // Dynamic mode rotates categories from the prompt itself, so
                // rdr_dispatch would only fight it. Diagnostic tool rdr_route
                // is hidden from agents. rdr_filter_tools stays:
                // it is the agent's fallback when no keyword in the prompt
                // matched, and it only adds categories unless asked to reset.
                if self.config.dynamic {
                    tools.retain(|tool| {
                        let name = tool.get("name").and_then(|n| n.as_str());
                        name != Some("rdr_dispatch") && name != Some("rdr_route")
                    });
                }

                let tools = self.merge_child_tools(tools, &categories).await;

                info!(count = tools.len(), categories = ?categories, "tools/list served");
                Some(JsonRpcResponse::ok(id, json!({ "tools": tools })))
            }
            "tools/call" => {
                let params = req.params.unwrap_or_default();
                // `rdr_call_tool` wraps `{name, arguments}`, the same shape as
                // tools/call params, so unwrap it and take the normal path:
                // the same gates, routing and logging apply.
                let params = match params.get("name").and_then(|n| n.as_str()) {
                    Some(meta::CALL) => params.get("arguments").cloned().unwrap_or_default(),
                    _ => params,
                };
                let tool_name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                if tool_name == meta::CALL {
                    return Some(JsonRpcResponse::err(id, -32602, "rdr_call_tool cannot call itself"));
                }
                let mut args = params.get("arguments").cloned().unwrap_or(json!({}));

                // Auto-normalize state to dict if client passed a string
                if tool_name.starts_with("rdr_") {
                    if let Some(s) = args.get("state").and_then(|v| v.as_str()) {
                        args["state"] = json!({ "text": s });
                    }
                }

                // Map synthetic or compatibility tool names to real upstream REA tools
                let effective_tool = match tool_name {
                    "rea_analyze_binary" => "open_binary",
                    "decompile_function" => "procedure_pseudo_code",
                    other => other,
                };

                if effective_tool == crate::hyperframes::TOOL {
                    if !within_ceiling(crate::hyperframes::CATEGORY, &self.profile_ceiling().await, false) {
                        return Some(JsonRpcResponse::err(
                            id, -32601, "Video tools are outside this session's profile",
                        ));
                    }
                    let (outcome, result) = match crate::hyperframes::render(&args).await {
                        Ok(artifact) => ("ok", json!({
                            "content": [{ "type": "text", "text": artifact.to_string() }],
                            "structuredContent": artifact
                        })),
                        Err(error) => ("err", json!({
                            "content": [{ "type": "text", "text": error }],
                            "isError": true
                        })),
                    };
                    record_mcp_tool_call(tool_name, "builtin", &args, outcome);
                    return Some(JsonRpcResponse::ok(id, result));
                }

                // 1. Check local gateway built-in tools (status, dispatch, filter_tools)
                if let Some(res) = self.dispatch_builtin_tool(effective_tool, &args).await {
                    record_mcp_tool_call(tool_name, "builtin", &args, "ok");
                    return Some(JsonRpcResponse::ok(id, res));
                }

                // 2. Resolve downstream server
                let mut server_id = {
                    let map = self.hub.tool_map.read().await;
                    map.get(effective_tool).cloned()
                };

                if server_id.is_none() {
                    let candidate = self.fallback_route_tool(effective_tool);
                    if let Some(cand) = candidate {
                        server_id = Some(cand);
                    } else {
                        // Scan downstream servers inside the ceiling, in id order.
                        let ceiling = self.profile_ceiling().await;
                        let mut scan: Vec<_> = self
                            .hub
                            .downstream
                            .iter()
                            .filter(|(_, c)| within_ceiling(&c.config.category, &ceiling, false))
                            .collect();
                        scan.sort_by(|a, b| a.0.cmp(b.0));
                        for (srv_id, client) in scan {
                            if let Ok(child_tools) = client.fetch_tools().await {
                                let mut map = self.hub.tool_map.write().await;
                                for t in child_tools {
                                    if let Some(name) = t.get("name").and_then(|n| n.as_str()) {
                                        map.insert(name.to_string(), srv_id.clone());
                                        if name == effective_tool {
                                            server_id = Some(srv_id.clone());
                                        }
                                    }
                                }
                                if server_id.is_some() {
                                    break;
                                }
                            }
                        }
                    }
                }

                let target_server = server_id;

                if let Some(srv) = target_server {
                    info!(tool = %effective_tool, original = %tool_name, server = %srv, "Forwarding tool call to downstream server");
                    if let Some(client) = self.hub.downstream.get(&srv) {
                        if !self.call_permitted(effective_tool, &srv, client).await {
                            warn!(tool = %effective_tool, server = %srv, "refusing call to a tool that was never advertised");
                            record_mcp_tool_call(tool_name, &srv, &args, "refused");
                            return Some(JsonRpcResponse::err(
                                id,
                                -32601,
                                format!(
                                    "Tool '{}' is not enabled in this session; enable its category with rdr_filter_tools first",
                                    tool_name
                                ),
                            ));
                        }
                        match client.call_tool(effective_tool, args.clone()).await {
                            Ok(res) => {
                                record_mcp_tool_call(tool_name, &srv, &args, "ok");
                                return Some(JsonRpcResponse::ok(id, res));
                            }
                            Err(e) => {
                                warn!(tool = %effective_tool, server = %srv, error = %e, "Downstream call failed, checking fallback handlers");
                                if let Some(fallback_res) =
                                    self.dispatch_fallback_tool(effective_tool, &args).await
                                {
                                    record_mcp_tool_call(tool_name, "fallback", &args, "ok");
                                    return Some(JsonRpcResponse::ok(id, fallback_res));
                                }
                                record_mcp_tool_call(tool_name, &srv, &args, "err");
                                return Some(JsonRpcResponse::err(id, -32603, e));
                            }
                        }
                    } else {
                        Some(JsonRpcResponse::err(
                            id,
                            -32603,
                            format!("Server {} not found", srv),
                        ))
                    }
                } else {
                    if let Some(fallback_res) =
                        self.dispatch_fallback_tool(effective_tool, &args).await
                    {
                        record_mcp_tool_call(tool_name, "fallback", &args, "ok");
                        return Some(JsonRpcResponse::ok(id, fallback_res));
                    }
                    warn!(tool = %tool_name, "Tool not found in any downstream server or built-in");
                    Some(JsonRpcResponse::err(
                        id,
                        -32601,
                        format!("Tool '{}' not found", tool_name),
                    ))
                }
            }
            "ping" => Some(JsonRpcResponse::ok(id, json!({}))),
            // Notifications (no id) never get a reply, known or not.
            _ if id.is_none() => None,
            // resources/*, prompts/*, ... are not declared in `capabilities`.
            other => Some(JsonRpcResponse::err(id, -32601, format!("Method not found: {}", other))),
        }
    }

    /// Appends the active children's tools after the built-in catalog, in a
    /// fixed order (children by id, each in its own order) so the same
    /// categories always render the same tools block. A name already claimed
    /// by an earlier child is skipped, keeping the list and `tool_map` agreed.
    async fn merge_child_tools(&self, mut tools: Vec<Value>, categories: &[String]) -> Vec<Value> {
        let mut active: Vec<(String, Arc<ChildMcpClient>)> = self
            .hub
            .downstream
            .iter()
            .filter(|(_, c)| categories.contains(&c.config.category))
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        active.sort_by(|a, b| a.0.cmp(&b.0));

        let per_server = self.child_tools_within_budget(active).await;

        let mut map = self.hub.tool_map.write().await;
        let mut advertised = self.advertised.write().await;
        let mut claimed: HashSet<String> = HashSet::new();
        for (srv_id, child_tools) in per_server {
            for t in child_tools {
                let Some(name) = t.get("name").and_then(|n| n.as_str()).map(str::to_string) else {
                    continue;
                };
                // Downstream servers expose their full surface. Only advertise
                // what the active categories permit, so `kicad` stays
                // observe-only and mutating tools need `kicad_edit`.
                if !kicad_tool_allowed(&name, &srv_id, categories) {
                    continue;
                }
                if !claimed.insert(name.clone()) {
                    tracing::debug!(tool = %name, server = %srv_id, "tool name already served by another child; skipped");
                    continue;
                }
                map.insert(name.clone(), srv_id.clone());
                advertised.insert(name.clone());
                // The built-in catalog may already describe it; keep that entry.
                if !tools.iter().any(|e| e.get("name").and_then(|n| n.as_str()) == Some(name.as_str())) {
                    tools.push(t);
                }
            }
        }
        tools
    }

    /// Each child's tool list, fetched in parallel within [`CHILD_LIST_BUDGET`],
    /// in the order given. A child that fails or runs over contributes its last
    /// good list (or nothing yet).
    async fn child_tools_within_budget(
        &self,
        clients: Vec<(String, Arc<ChildMcpClient>)>,
    ) -> Vec<(String, Vec<Value>)> {
        // Detached: a fetch that outlives the budget keeps going. Cancelling it
        // would kill a half-started child (npx rea takes longer than the
        // budget), so it would never warm up.
        let fetches: Vec<_> = clients
            .into_iter()
            .map(|(id, client)| (id, tokio::spawn(async move { client.fetch_tools().await })))
            .collect();

        let deadline = tokio::time::Instant::now() + CHILD_LIST_BUDGET;
        let mut per_server = Vec::new();
        for (srv_id, mut handle) in fetches {
            match tokio::time::timeout_at(deadline, &mut handle).await {
                Ok(Ok(Ok(fetched))) => {
                    self.hub.last_good.write().await.insert(srv_id.clone(), fetched.clone());
                    per_server.push((srv_id, fetched));
                    continue;
                }
                Ok(Ok(Err(e))) => warn!(server = %srv_id, error = %e, "tools/list failed; serving last good list"),
                Ok(Err(e)) => warn!(server = %srv_id, error = %e, "tools/list task failed"),
                Err(_) => {
                    info!(server = %srv_id, "tools/list over budget; finishing in background");
                    self.finish_late_fetch(srv_id.clone(), handle);
                }
            }
            if let Some(prev) = self.hub.last_good.read().await.get(&srv_id) {
                per_server.push((srv_id, prev.clone()));
            }
        }
        per_server
    }

    /// Waits out a slow child's tool list and announces it once it lands, so
    /// the client picks those tools up without asking again.
    fn finish_late_fetch(
        &self,
        srv_id: String,
        handle: tokio::task::JoinHandle<Result<Vec<Value>, String>>,
    ) {
        let last_good = Arc::clone(&self.hub.last_good);
        let notif_tx = self.notif_tx.clone();
        let meta_surface = self.config.meta;
        tokio::spawn(async move {
            let Ok(Ok(fetched)) = handle.await else { return };
            let changed = last_good.write().await.insert(srv_id.clone(), fetched.clone()).as_ref() != Some(&fetched);
            if changed && !meta_surface {
                info!(server = %srv_id, "late tools/list landed; sending tools/list_changed");
                if let Some(tx) = notif_tx {
                    let _ = tx.try_send(
                        json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed", "params": {} }).to_string(),
                    );
                }
            }
        });
    }

    /// A downstream call goes through only when its gate is open now (mutating
    /// KiCad tools need `kicad_edit`, so a `reset` revokes them) and the tool
    /// was advertised this session or its server is inside the ceiling.
    async fn call_permitted(&self, tool: &str, srv: &str, client: &ChildMcpClient) -> bool {
        let current = match self.active_categories.read().await.clone() {
            Some(c) => c,
            None => self.profile_floor().await,
        };
        if !kicad_tool_allowed(tool, srv, &current) {
            return false;
        }
        self.advertised.read().await.contains(tool)
            || within_ceiling(&client.config.category, &self.profile_ceiling().await, false)
    }

    /// Everything `rdr_search_tools` can find inside the ceiling: the static
    /// catalogs, each child's last good list, and a fresh fetch (within the
    /// budget) of the children the query or `category` points at. Child tools
    /// are registered for routing, so `rdr_call_tool` finds their server.
    async fn meta_index(&self, query: &str, category: Option<&str>) -> Vec<meta::IndexedTool> {
        let ceiling = self.profile_ceiling().await;
        let mut cats = ceiling.clone();
        if ceiling.iter().any(|c| c == "kicad") {
            cats.push("kicad_edit".to_string());
        }
        let category_map = crate::gating::tool_category_map();
        let effective = |name: &str, srv: Option<&str>, fallback: &str| -> String {
            let cat = category_map.get(name).map(|c| c.to_string()).unwrap_or_else(|| fallback.to_string());
            if srv.is_some_and(|s| !kicad_tool_allowed(name, s, &["kicad".to_string()])) {
                "kicad_edit".to_string()
            } else {
                cat
            }
        };

        let mut index = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let push = |index: &mut Vec<meta::IndexedTool>, seen: &mut HashSet<String>, tool: Value, cat: String| {
            let Some(name) = tool.get("name").and_then(|n| n.as_str()).map(str::to_string) else { return };
            if cat == "core" || category.is_some_and(|c| c != cat) || !seen.insert(name) {
                return;
            }
            let requires = (cat == "kicad_edit").then_some("kicad_edit");
            index.push(meta::IndexedTool { tool, category: cat, requires });
        };

        let static_tools = get_tools_for_categories(&cats);
        for tool in static_tools.get("tools").and_then(|t| t.as_array()).cloned().unwrap_or_default() {
            let name = tool.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let srv = crate::catalog::kicad::kicad_tool_server(&name);
            let cat = effective(&name, srv, "core");
            push(&mut index, &mut seen, tool, cat);
        }

        let mut wanted = filter_tools_by_prompt(query);
        if let Some(c) = category {
            wanted.push(if c == "kicad_edit" { "kicad".to_string() } else { c.to_string() });
        }
        let mut clients: Vec<(String, Arc<ChildMcpClient>)> = Vec::new();
        let mut cached: Vec<(String, Vec<Value>)> = Vec::new();
        let mut ids: Vec<&String> = self.hub.downstream.keys().collect();
        ids.sort();
        for srv_id in ids {
            let client = &self.hub.downstream[srv_id];
            if !within_ceiling(&client.config.category, &ceiling, false) {
                continue;
            }
            if let Some(prev) = self.hub.last_good.read().await.get(srv_id) {
                cached.push((srv_id.clone(), prev.clone()));
            } else if wanted.contains(&client.config.category) {
                clients.push((srv_id.clone(), Arc::clone(client)));
            }
        }
        let mut per_server = cached;
        per_server.extend(self.child_tools_within_budget(clients).await);
        per_server.sort_by(|a, b| a.0.cmp(&b.0));

        let mut map = self.hub.tool_map.write().await;
        for (srv_id, tools) in per_server {
            let fallback = self.hub.downstream[&srv_id].config.category.clone();
            for tool in tools {
                let Some(name) = tool.get("name").and_then(|n| n.as_str()).map(str::to_string) else { continue };
                map.entry(name.clone()).or_insert_with(|| srv_id.clone());
                let cat = effective(&name, Some(&srv_id), &fallback);
                push(&mut index, &mut seen, tool, cat);
            }
        }
        index
    }

    async fn dispatch_builtin_tool(&self, name: &str, args: &Value) -> Option<Value> {
        match name {
            meta::SEARCH => {
                let query = args.get("query").and_then(|q| q.as_str()).unwrap_or("");
                let category = args.get("category").and_then(|c| c.as_str()).map(|c| c.trim().to_lowercase());
                let index = self.meta_index(query, category.as_deref()).await;
                let hits = meta::search(&index, query, args.get("limit").and_then(Value::as_u64));
                Some(json!({ "content": [{ "type": "text", "text": meta::render_hits(&hits, query) }] }))
            }
            meta::DESCRIBE => {
                let wanted = args.get("name").and_then(|n| n.as_str()).unwrap_or("");
                // The name itself is the query, so its category's children are fetched.
                let index = self.meta_index(wanted, None).await;
                Some(match index.iter().find(|t| t.name() == wanted) {
                    Some(t) => {
                        let mut text = serde_json::to_string_pretty(&t.tool).unwrap_or_default();
                        if let Some(req) = t.requires {
                            text.push_str(&format!("\n\nCall needs rdr_filter_tools with categories ['{req}'] first."));
                        }
                        json!({ "content": [{ "type": "text", "text": text }] })
                    }
                    None => json!({
                        "content": [{ "type": "text", "text": format!("No tool named '{wanted}' in this session's categories. Use rdr_search_tools.") }],
                        "isError": true
                    }),
                })
            }
            "rdr_status" => {
                let cats = self.resolve_active_categories(None).await;
                let mut downstream_names: Vec<String> = self.hub.downstream.keys().cloned().collect();
                downstream_names.sort();
                let mut info_text = format!(
                    "Laya Unified MCP Gateway v1.0.0\nActive categories: {:?}\nDownstream: {}\nBuilt-in: rdr_route, rdr_predict, rdr_preset (inference via LAYA_INFER_URL)",
                    cats,
                    downstream_names.join(", ")
                );
                if let Some(cache) = proxy_cache_summary().await {
                    info_text.push_str("\n");
                    info_text.push_str(&cache);
                }
                if let Some(stats) = proxy_cache_stats_summary().await {
                    info_text.push_str("\n");
                    info_text.push_str(&stats);
                }
                if let Some(pool) = proxy_free_pool_summary().await {
                    info_text.push_str("\n");
                    info_text.push_str(&pool);
                }
                Some(json!({
                    "content": [{ "type": "text", "text": info_text }]
                }))
            }
            "rdr_dispatch" => {
                let prompt = args.get("prompt").and_then(|p| p.as_str()).unwrap_or("");
                let (cats, _) = self.grow_categories(filter_tools_by_prompt(prompt), false, false).await;
                crate::gating::record_route_activation(
                    "rdr_dispatch",
                    &cats,
                    if prompt.is_empty() {
                        None
                    } else {
                        Some(prompt)
                    },
                );
                let resp_text = format!(
                    "Laya dispatch successful for prompt. Active tool categories updated to: {:?}",
                    cats
                );
                Some(json!({
                    "content": [{ "type": "text", "text": resp_text }],
                    "categories": cats
                }))
            }
            "rdr_filter_tools" => {
                let mut new_cats = None;
                if let Some(cats_val) = args.get("categories").and_then(|c| c.as_array()) {
                    let parsed: Vec<String> = cats_val
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect();
                    if !parsed.is_empty() {
                        new_cats = Some(parsed);
                    }
                } else if let Some(prompt) = args.get("prompt").and_then(|p| p.as_str()) {
                    new_cats = Some(filter_tools_by_prompt(prompt));
                }

                // Explicit categories may enable explicit-only ones (kicad_edit);
                // `reset: true` replaces the set instead of adding to it.
                let explicit = args.get("categories").is_some();
                let reset = args.get("reset").and_then(|r| r.as_bool()).unwrap_or(false);
                let (final_cats, _) = self
                    .grow_categories(new_cats.unwrap_or_default(), explicit, reset)
                    .await;
                let p_opt = args.get("prompt").and_then(|p| p.as_str());
                crate::gating::record_route_activation("rdr_filter_tools", &final_cats, p_opt);
                Some(json!({
                    "content": [{ "type": "text", "text": format!("Active tool categories set to: {:?}", final_cats) }],
                    "categories": final_cats
                }))
            }
            "rdr_route" => {
                let state = args.get("state").cloned().unwrap_or(Value::Null);
                let questions = args.get("questions").cloned().unwrap_or(json!({}));
                let opts = route_options(args);
                Some(match agent_tools::rdr_route(&state, &questions, &opts) {
                    Ok(result) => mcp_ok(json!(result)),
                    Err(err) => mcp_err(err),
                })
            }
            "rdr_predict" => {
                let state = args.get("state").cloned().unwrap_or(Value::Null);
                let questions = args.get("questions").cloned().unwrap_or(json!({}));
                let opts = route_options(args);
                let question_map = questions.as_object().cloned().unwrap_or_default();

                let checkpoint = match args.get("model").and_then(Value::as_str) {
                    Some(model) if !model.eq_ignore_ascii_case("auto") => model.to_string(),
                    _ => match route(&state, &question_map, &opts) {
                        Ok(decision) => decision.model,
                        Err(err) => {
                            return Some(mcp_err(ToolError::new(
                                ToolErrorCode::InvalidModel,
                                err.to_string(),
                            )));
                        }
                    },
                };

                let payload = fetch_prediction(&checkpoint, &state, &question_map).await;
                let predictor = PrecomputedPredictor::new(payload);
                Some(
                    match agent_tools::rdr_predict(
                        &predictor,
                        &state,
                        &questions,
                        args.get("model"),
                        &opts,
                    ) {
                        Ok(result) => mcp_ok(json!(result)),
                        Err(err) => mcp_err(err),
                    },
                )
            }
            "rdr_preset" => {
                let preset = args.get("preset").cloned().unwrap_or(Value::Null);
                let state = args.get("state").cloned().unwrap_or(Value::Null);
                let opts = route_options(args);

                let questions = match agent_tools::validate_preset(&preset) {
                    Ok(preset) => preset.questions(),
                    Err(err) => return Some(mcp_err(err)),
                };
                let checkpoint = match route(&state, &questions, &opts) {
                    Ok(decision) => decision.model,
                    Err(err) => {
                        return Some(mcp_err(ToolError::new(
                            ToolErrorCode::InvalidModel,
                            err.to_string(),
                        )));
                    }
                };

                let payload = fetch_prediction(&checkpoint, &state, &questions).await;
                let predictor = PrecomputedPredictor::new(payload);
                Some(
                    match agent_tools::rdr_preset(&predictor, &preset, &state, &opts) {
                        Ok(result) => mcp_ok(json!(result)),
                        Err(err) => mcp_err(err),
                    },
                )
            }
            "rdr_shortlist" => Some(mcp_err(ToolError::new(
                ToolErrorCode::Unavailable,
                "rdr_shortlist needs an embedding backend, which is not ported to Rust yet; \
                 refusing to rank without one",
            ))),
            "net2llm" | "export_schematic_graph" => execute_net2llm(args).await,
            "jules_list_sessions" => {
                let limit = args.get("limit").and_then(|l| l.as_u64()).unwrap_or(15) as usize;
                match run_jules_cmd(&["remote", "list", "--session"]).await {
                    Ok(text) => {
                        let lines: Vec<&str> = text.lines().take(limit + 2).collect();
                        let result_text = lines.join("\n");
                        Some(json!({
                            "content": [{ "type": "text", "text": result_text }]
                        }))
                    }
                    Err(e) => Some(json!({
                        "content": [{ "type": "text", "text": format!("Error listing Jules sessions: {}", e) }]
                    })),
                }
            }
            "jules_check_work" | "jules_get_session" => {
                let mut session_id = args
                    .get("session_id")
                    .and_then(|s| s.as_str())
                    .map(|s| s.trim().to_string());
                let apply = args.get("apply").and_then(|a| a.as_bool()).unwrap_or(false);

                if session_id.as_ref().map(|s| s.is_empty()).unwrap_or(true) {
                    if let Ok(text) = run_jules_cmd(&["remote", "list", "--session"]).await {
                        for line in text.lines().skip(1) {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                if let Some(id) = trimmed.split_whitespace().next() {
                                    session_id = Some(id.to_string());
                                    break;
                                }
                            }
                        }
                    }
                }

                if let Some(id) = session_id {
                    let mut cmd_args = vec!["remote", "pull", "--session", &id];
                    if apply {
                        cmd_args.push("--apply");
                    }
                    match run_jules_cmd(&cmd_args).await {
                        Ok(diff) => {
                            let report = format!(
                                "Jules Session {} Work Summary (apply={}):\n\n{}",
                                id, apply, diff
                            );
                            Some(json!({
                                "content": [{ "type": "text", "text": report }]
                            }))
                        }
                        Err(e) => Some(json!({
                            "content": [{ "type": "text", "text": format!("Error checking work for Jules session {}: {}", id, e) }]
                        })),
                    }
                } else {
                    Some(json!({
                        "content": [{ "type": "text", "text": "No Jules sessions found." }]
                    }))
                }
            }
            "jules_create_session" => {
                let repo = args
                    .get("repo")
                    .and_then(|r| r.as_str())
                    .unwrap_or("JohnGF/etymologyAtlas");
                let prompt = args.get("prompt").and_then(|p| p.as_str()).unwrap_or("");
                match run_jules_cmd(&["remote", "new", "--repo", repo, "--session", prompt]).await {
                    Ok(resp) => Some(json!({
                        "content": [{ "type": "text", "text": resp }]
                    })),
                    Err(error) => Some(jules_unavailable(repo, prompt, &error.to_string())),
                }
            }
            _ => None,
        }
    }

    async fn dispatch_fallback_tool(&self, name: &str, args: &Value) -> Option<Value> {
        // Cloud wrappers run natively. They are only reached when no downstream
        // server claims the name, i.e. when the Python `rdr_cloud` bridge is
        // absent; a wrapper that cannot run returns an explicit unavailable
        // error rather than a success-shaped placeholder.
        if let Some(wrapper) = crate::catalog::cloud::cloud_wrapper_for_tool(name) {
            let arg = args
                .get("arg")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            return Some(match crate::cloud_runner::run_wrapper(wrapper, arg).await {
                Ok(run) => json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&run.to_json())
                            .unwrap_or_else(|_| run.stdout.clone())
                    }]
                }),
                Err(error) => json!({
                    "content": [{
                        "type": "text",
                        "text": format!("{}: {}", error.code(), error.message())
                    }],
                    "isError": true
                }),
            });
        }
        if let Some(wrapper) = crate::catalog::hub::hub_wrapper_for_tool(name) {
            let arg = args
                .get("arg")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            return Some(match crate::hub_runner::run_wrapper(wrapper, arg).await {
                Ok(run) => json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&run.to_json())
                            .unwrap_or_else(|_| run.stdout.clone())
                    }]
                }),
                Err(error) => json!({
                    "content": [{
                        "type": "text",
                        "text": format!("{}: {}", error.code(), error.message())
                    }],
                    "isError": true
                }),
            });
        }
        match name {
            // NOTE: rdr_preset / rdr_predict / rdr_route / rdr_shortlist are
            // deliberately NOT handled here. They are advertised by the Python
            // `rdr_core` child; if that child errors or is missing, returning a
            // fabricated {"action":"allow"} verdict would be fail-open on a
            // safety tool. They must surface as -32603 instead.
            "jules_list_sessions" => {
                let limit = args.get("limit").and_then(|l| l.as_u64()).unwrap_or(15) as usize;
                match run_jules_cmd(&["remote", "list", "--session"]).await {
                    Ok(text) => {
                        let lines: Vec<&str> = text.lines().take(limit + 2).collect();
                        let result_text = lines.join("\n");
                        Some(json!({
                            "content": [{ "type": "text", "text": result_text }]
                        }))
                    }
                    Err(e) => Some(json!({
                        "content": [{ "type": "text", "text": format!("Error listing Jules sessions: {}", e) }]
                    })),
                }
            }
            "jules_create_session" => {
                let repo = args
                    .get("repo")
                    .and_then(|r| r.as_str())
                    .unwrap_or("JohnGF/etymologyAtlas");
                let prompt = args.get("prompt").and_then(|p| p.as_str()).unwrap_or("");
                match run_jules_cmd(&["remote", "new", "--repo", repo, "--session", prompt]).await {
                    Ok(resp) => Some(json!({
                        "content": [{ "type": "text", "text": resp }]
                    })),
                    Err(error) => Some(jules_unavailable(repo, prompt, &error.to_string())),
                }
            }
            "net2llm" | "export_schematic_graph" => execute_net2llm(args).await,
            // No REA stand-ins: a made-up binary summary or empty pseudocode
            // reads as a real result. A dead REA server surfaces its error.
            _ => None,
        }
    }

    fn fallback_route_tool(&self, name: &str) -> Option<String> {
        let n = name.to_lowercase();
        // Exact-name routing for every tool the gateway advertises, checked
        // before the keyword heuristics below. Without this, a real read tool
        // such as `validate_schematic` would be sent to the JLCPCB server on
        // the substring "schematic" and fail there.
        if let Some(server) = kicad_tool_server(name) {
            return Some(server.to_string());
        }

        if n == "net2llm" || n == "export_schematic_graph" {
            Some("kicad_sensor_fab".to_string())
        } else if n.starts_with("search_jlcpcb")
            || n.contains("schematic")
            || n.starts_with("jlcpcb")
        {
            Some("kicad_jlcpcb".to_string())
        } else if n.starts_with("sensor_")
            || n.starts_with("fab_")
            || n.contains("electrode")
            || n.contains("keepout")
            || n.contains("thermal_relief")
            || n.contains("easyeda")
        {
            Some("kicad_sensor_fab".to_string())
        } else if n.starts_with("kicad_")
            || n.contains("component")
            || n.contains("board")
            || n.contains("footprint")
            || n.contains("project")
            || n.contains("drc")
            || n.contains("layer")
            || n.contains("track")
            || n.contains("via")
        {
            Some("kicad".to_string())
        } else if n.starts_with("rea_")
            || n == "open_binary"
            || n.contains("navigation_context")
            || n.contains("address_context")
            || n.contains("decompile")
            || n.contains("disassembl")
            || n.contains("ghidra")
        {
            Some("rea".to_string())
        } else if n.starts_with("li_") || n.starts_with("linkedin") {
            Some("marketing".to_string())
        } else if n.starts_with("jules") {
            Some("jules".to_string())
        } else if n == "rdr_predict"
            || n == "rdr_preset"
            || n == "rdr_route"
            || n == "rdr_shortlist"
        {
            Some("rdr_core".to_string())
        } else {
            None
        }
    }
}

/// The fixed meta-surface tools block: core `rdr_*` tools (without
/// `rdr_dispatch`, whose job of rotating the list does not exist here) plus
/// search, describe and call.
fn meta_surface_tools() -> Vec<Value> {
    let core = get_tools_for_categories(&["core".to_string()]);
    let mut tools: Vec<Value> = core
        .get("tools")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| t.get("name").and_then(|n| n.as_str()) != Some("rdr_dispatch"))
        .collect();
    tools.extend(meta::tools_json());
    tools
}

/// The downstream MCP servers, loaded from configuration with built-in fallbacks.
fn downstream_children() -> HashMap<String, Arc<ChildMcpClient>> {
    crate::registry::build_downstream_children()
}

fn route_options(args: &Value) -> RouteOptions {
    let string = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    RouteOptions {
        model: string("model"),
        task: string("task"),
        lang: string("lang"),
        lang_guess: string("lang_guess"),
        router_lang_guess: None,
        auto_task_detection: args
            .get("auto_task_detection")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// MCP success envelope. The payload is JSON text, matching the tool contract.
fn mcp_ok(value: Value) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&value).unwrap_or_default()
        }]
    })
}

/// MCP failure envelope. `isError` plus a stable code; never a success shape.
fn mcp_err(err: ToolError) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": format!("{}: {}", err.code, err.message)
        }],
        "isError": true,
        "error": {
            "code": err.code.as_str(),
            "message": err.message
        }
    })
}

fn record_mcp_tool_call(tool: &str, server: &str, args: &Value, status: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let detail = args
        .get("prompt")
        .or_else(|| args.get("preset"))
        .or_else(|| args.get("query"))
        .or_else(|| args.get("board_path"))
        .or_else(|| args.get("path"))
        .or_else(|| args.get("repo"))
        .or_else(|| args.get("state"))
        .and_then(|v| {
            if let Some(s) = v.as_str() {
                Some(s.to_string())
            } else if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
                Some(t.to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();

    let clean_detail = crate::gating::safe_head(&detail, 60);

    let entry = serde_json::json!({
        "timestamp": now,
        "tool": tool,
        "server": server,
        "action": clean_detail,
        "status": status,
    });

    if let Ok(line) = serde_json::to_string(&entry) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/rdr_mcp_tool_calls.jsonl")
        {
            use std::io::Write;
            let _ = writeln!(f, "{}", line);
        }
    }
}

/// A failed `jules` CLI call, reported as the transport gap it is.
///
/// `laya/mcp/native.py` answered this case with a constant `status: success`
/// object. The tool now returns `isError: true` plus the credential state, so a
/// caller can tell "no credentials" from "no transport".
fn jules_unavailable(repo: &str, prompt: &str, detail: &str) -> Value {
    let credentials = crate::native::JulesCredentials::from_host();
    let reason = match crate::native::execute_jules_action(
        None,
        &credentials,
        "create_session",
        repo,
        prompt,
    ) {
        Ok(action) => action.detail.unwrap_or_else(|| "dispatched".to_string()),
        Err(error) => error.message(),
    };
    json!({
        "content": [{
            "type": "text",
            "text": format!("jules_create_session unavailable: {reason} (jules CLI: {detail})")
        }],
        "isError": true
    })
}

pub(crate) async fn run_jules_cmd(args: &[&str]) -> Result<String, String> {
    let jules_bin = if std::path::Path::new("/home/john/.local/bin/jules").exists() {
        "/home/john/.local/bin/jules"
    } else {
        "jules"
    };
    let out = tokio::process::Command::new(jules_bin)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("Failed to execute jules CLI: {}", e))?;

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok(if stdout.is_empty() { stderr } else { stdout })
    } else {
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

pub(crate) async fn execute_net2llm(args: &Value) -> Option<Value> {
    let path = args.get("path").and_then(|p| p.as_str()).unwrap_or(".");
    let all_sheets = args
        .get("all_sheets")
        .and_then(|a| a.as_bool())
        .unwrap_or(false);
    let net2llm_bin = if std::path::Path::new("/home/john/.local/bin/net2llm").exists() {
        "/home/john/.local/bin/net2llm"
    } else {
        "net2llm"
    };
    let mut cmd = tokio::process::Command::new(net2llm_bin);
    cmd.arg("--stdout");
    if all_sheets {
        cmd.arg("--all-sheets");
    }
    cmd.arg(path);
    match cmd.output().await {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            let err = String::from_utf8_lossy(&out.stderr).to_string();
            if out.status.success() && !text.is_empty() {
                Some(json!({
                    "content": [{ "type": "text", "text": text }]
                }))
            } else {
                Some(json!({
                    "content": [{ "type": "text", "text": format!("net2llm error: {}\n{}", err, text) }],
                    "isError": true
                }))
            }
        }
        Err(e) => Some(json!({
            "content": [{ "type": "text", "text": format!("Failed to execute net2llm: {}", e) }],
            "isError": true
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jules_fallback_is_an_error_not_a_fabricated_success() {
        let value = jules_unavailable("owner/repo", "do the thing", "cli missing");

        assert_eq!(value["isError"], json!(true));
        let text = value["content"][0]["text"].as_str().expect("text content");
        assert!(text.contains("unavailable"), "{text}");
        assert!(text.contains("cli missing"), "{text}");
        assert!(
            !text.contains("Successfully dispatched"),
            "fabricated success leaked back in: {text}"
        );
        assert!(value.get("status").is_none(), "{value}");
    }

    #[test]
    fn former_category_names_resolve_to_current_ones() {
        assert_eq!(canonical(vec!["linkedin".into()]), vec!["core", "marketing"]);
        assert_eq!(canonical(vec!["linkedin".into(), "marketing".into()]), vec!["core", "marketing"]);
        assert_eq!(resolve_alias("cloud"), "cloud");
    }

    #[test]
    fn dynamic_categories_narrow_to_the_prompt() {
        let full: Vec<String> = ["core", "kicad", "rea", "jules", "marketing", "cloud", "hub"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        assert_eq!(
            dynamic_categories("audit this pcb for drc", &full),
            vec!["core", "kicad"]
        );
        assert_eq!(
            dynamic_categories("reverse engineer this binary", &full),
            vec!["core", "rea"]
        );
        assert_eq!(
            dynamic_categories("draft a linkedin post", &full),
            vec!["core", "marketing"]
        );
        assert_eq!(
            dynamic_categories("let's do marketing", &full),
            vec!["core", "marketing"]
        );
        assert_eq!(
            dynamic_categories("rename this variable", &full),
            vec!["core"]
        );
    }

    #[test]
    fn dynamic_categories_never_exceed_the_ceiling() {
        let core = vec!["core".to_string()];
        assert_eq!(
            dynamic_categories("audit this pcb for drc", &core),
            vec!["core"]
        );
    }
}
