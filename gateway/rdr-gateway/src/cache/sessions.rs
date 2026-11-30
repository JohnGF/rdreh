//! Per-conversation provider prompt-cache tracking.
//!
//! A provider cache entry lives for a TTL measured from the *start* of the last
//! request that read or wrote it, and every read refreshes it for free. This
//! module follows each conversation's expiry so the proxy can warn before a
//! cached prefix lapses and, when allowed, send a keepalive that only bills a
//! cache read (`max_tokens: 0`).
//!
//! It is pure bookkeeping: time is passed in, and the side effects (warnings,
//! pings) are returned as [`CacheAction`]s for the caller to carry out.

use super::{extract_cache_hints, CachedUsage};
use crate::providers::BackendTarget;
use axum::http::HeaderMap;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::hash_map::DefaultHasher,
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// Most sessions kept at once; the least recently used is dropped first.
const MAX_SESSIONS: usize = 256;
/// Most sessions holding a replay body (request bodies can be megabytes).
const MAX_REPLAYS: usize = 16;
/// A turn that never reports back is forgotten after this long.
const PENDING_TIMEOUT: Duration = Duration::from_secs(600);
/// How long a lapsed session is kept for display and miss attribution.
const SESSION_RETENTION: Duration = Duration::from_secs(3600);

/// What the client sent, reduced to what decides cache reuse.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnFingerprint {
    /// Stable conversation id: system prompt plus everything up to the first user turn.
    pub key: String,
    /// Tool definitions sit at the top of the prefix; any change re-caches everything.
    pub tools_hash: u64,
    /// One hash per message, to tell an appended turn from an edited history.
    pub message_hashes: Vec<u64>,
}

fn hash_value(v: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    serde_json::to_string(v).unwrap_or_default().hash(&mut h);
    h.finish()
}

impl TurnFingerprint {
    /// Fingerprints an Anthropic- or OpenAI-shaped request body as the client sent it.
    pub fn of(payload: &Value) -> Self {
        let messages = payload.get("messages").and_then(|m| m.as_array()).map(Vec::as_slice).unwrap_or(&[]);
        let first_user = messages
            .iter()
            .position(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
            .map(|i| i + 1)
            .unwrap_or(messages.len());
        let anchor = serde_json::json!({
            "system": payload.get("system"),
            "head": &messages[..first_user],
        });
        let d = digest(&SHA256, serde_json::to_string(&anchor).unwrap_or_default().as_bytes());
        let key = d.as_ref()[..8].iter().map(|b| format!("{:02x}", b)).collect();
        Self {
            key,
            tools_hash: payload.get("tools").map(hash_value).unwrap_or(0),
            message_hashes: messages.iter().map(hash_value).collect(),
        }
    }
}

/// Cache lifetime for a turn: what the client asked for, or a provider estimate.
///
/// Anthropic caches only at explicit breakpoints, and the proxy forwards them
/// only on the direct path; translated requests lose them. OpenAI caches
/// automatically for roughly 5–10 minutes. Other providers either keep entries
/// for hours (DeepSeek) or don't document a lifetime, so they get no countdown.
pub fn turn_ttl(provider: &str, client_payload: &Value) -> Option<(Duration, bool)> {
    match provider {
        "Anthropic Direct" => extract_cache_hints(client_payload)
            .max_ttl_secs
            .map(|s| (Duration::from_secs(s), false)),
        "OpenAI Direct" => Some((Duration::from_secs(300), true)),
        _ => None,
    }
}

/// Why a turn that could have read the cache did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissReason {
    /// First turn of the conversation.
    Cold,
    /// The previous entry lapsed before this request started.
    TtlExpired,
    /// Only in records from before the proxy stopped compacting.
    Compaction,
    /// The tool set changed (e.g. an MCP `tools/list_changed`).
    ToolsChanged,
    /// A different model; caches are model-scoped.
    ModelChanged,
    /// Earlier messages were edited rather than appended to.
    PrefixChanged,
    /// Nothing visible changed: below the cacheable minimum, no breakpoint, or provider-side.
    Unexplained,
}

/// What a keepalive needs: where the last real request went and what it was.
#[derive(Clone)]
pub struct Replay {
    pub url: String,
    pub headers: HeaderMap,
    /// Already reshaped by [`keepalive_body`].
    pub body: Arc<Value>,
}

impl std::fmt::Debug for Replay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Headers carry the API key.
        f.debug_struct("Replay").field("url", &self.url).finish_non_exhaustive()
    }
}

/// Reshapes a real Anthropic request into a cache-only keepalive.
///
/// `max_tokens: 0` runs prefill (refreshing every breakpoint the prefix reaches)
/// and bills no output. Thinking and effort stay as sent, since both are part of
/// the cached prefix. The API rejects `max_tokens: 0` with streaming (dropped
/// here: a transport option, not part of the prefix), extended thinking,
/// structured outputs and forced tool choice; those return the reason instead.
pub fn keepalive_body(body: &Value) -> Result<Value, &'static str> {
    if body.pointer("/thinking/type").and_then(|t| t.as_str()) == Some("enabled") {
        return Err("extended thinking (budget_tokens) cannot be kept warm; consider ttl \"1h\"");
    }
    if body.pointer("/output_config/format").is_some() {
        return Err("structured outputs cannot be kept warm; consider ttl \"1h\"");
    }
    if matches!(body.pointer("/tool_choice/type").and_then(|t| t.as_str()), Some("any") | Some("tool")) {
        return Err("forced tool_choice cannot be kept warm; consider ttl \"1h\"");
    }
    let mut out = body.clone();
    let obj = out.as_object_mut().ok_or("request body is not an object")?;
    obj.insert("max_tokens".into(), Value::from(0));
    obj.remove("stream");
    Ok(out)
}

/// How the tracker may spend money on keepalives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepalivePolicy {
    /// Never ping; warnings only.
    Off,
    /// Ping only after the user arms a session for the current idle stretch.
    Ask,
    /// Arm every session with `max_pings` after each real turn.
    Auto,
}

impl KeepalivePolicy {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" => Self::Off,
            "auto" | "on" | "1" => Self::Auto,
            _ => Self::Ask,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub policy: KeepalivePolicy,
    /// Pings allowed per idle stretch in `Auto`, and the default when arming in `Ask`.
    pub max_pings: u32,
    /// Warn this long before expiry.
    pub warn_lead: Duration,
    /// Ping this long before expiry.
    pub ping_lead: Duration,
    /// Smaller prefixes are cheap to re-cache and not worth a warning.
    pub min_prefix_tokens: u64,
    /// Route a conversation back to the backend holding its warm cache.
    pub affinity: bool,
    /// Prompts smaller than this are cheap to re-cache; route them freely.
    pub affinity_min_tokens: u64,
    /// How long a cache is presumed warm when the provider states no TTL.
    pub affinity_window: Duration,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            policy: KeepalivePolicy::Ask,
            max_pings: 3,
            warn_lead: Duration::from_secs(90),
            ping_lead: Duration::from_secs(20),
            min_prefix_tokens: 20_000,
            affinity: true,
            affinity_min_tokens: 8_000,
            affinity_window: Duration::from_secs(600),
        }
    }
}

impl WatchConfig {
    /// Reads `LAYA_CACHE_KEEPALIVE`, `LAYA_CACHE_KEEPALIVE_MAX`, `LAYA_CACHE_WARN_SECS`,
    /// `LAYA_CACHE_PING_SECS`, `LAYA_CACHE_MIN_TOKENS`, `LAYA_CACHE_AFFINITY` (0 disables),
    /// `LAYA_CACHE_AFFINITY_MIN_TOKENS` and `LAYA_CACHE_AFFINITY_SECS`.
    pub fn from_env() -> Self {
        let d = Self::default();
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok());
        Self {
            policy: std::env::var("LAYA_CACHE_KEEPALIVE").map(|v| KeepalivePolicy::parse(&v)).unwrap_or(d.policy),
            max_pings: num("LAYA_CACHE_KEEPALIVE_MAX").map(|n| n as u32).unwrap_or(d.max_pings),
            warn_lead: num("LAYA_CACHE_WARN_SECS").map(Duration::from_secs).unwrap_or(d.warn_lead),
            ping_lead: num("LAYA_CACHE_PING_SECS").map(Duration::from_secs).unwrap_or(d.ping_lead),
            min_prefix_tokens: num("LAYA_CACHE_MIN_TOKENS").unwrap_or(d.min_prefix_tokens),
            affinity: std::env::var("LAYA_CACHE_AFFINITY").map(|v| v.trim() != "0").unwrap_or(d.affinity),
            affinity_min_tokens: num("LAYA_CACHE_AFFINITY_MIN_TOKENS").unwrap_or(d.affinity_min_tokens),
            affinity_window: num("LAYA_CACHE_AFFINITY_SECS").map(Duration::from_secs).unwrap_or(d.affinity_window),
        }
    }
}

/// Everything known about one conversation's cache entry.
#[derive(Debug, Clone)]
pub struct CacheSession {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub model: String,
    pub ttl: Option<Duration>,
    pub ttl_estimated: bool,
    pub last_request_at: Instant,
    pub last_request_wall: SystemTime,
    pub expires_at: Option<Instant>,
    /// Cached prefix size from the last turn (read + written tokens).
    pub prefix_tokens: u64,
    /// Whole prompt of the last turn; what an implicit cache may hold.
    pub last_prompt_tokens: u64,
    /// The backend that served the last turn, for cache affinity.
    last_backend: Option<BackendTarget>,
    /// The tier the router picked for the last routed turn; a warm turn reuses
    /// it instead of classifying again.
    pub last_tier: Option<String>,
    pub turns: u32,
    pub hits: u32,
    pub misses: u32,
    pub last_miss: Option<MissReason>,
    /// Turns that landed on a different model than the turn before.
    pub model_switches: u32,
    tools_hash: u64,
    message_hashes: Vec<u64>,
    replay: Option<Replay>,
    /// Why this session cannot be kept warm, when it cannot.
    pub keepalive_blocker: Option<&'static str>,
    /// Pings still allowed in the current idle stretch.
    pub armed: u32,
    pub pings_sent: u32,
    pub ping_read_tokens: u64,
    ping_in_flight: bool,
    /// Expiry already warned about, so each window warns once.
    warned_for: Option<Instant>,
    /// Expiry already reported as lapsed.
    expired_for: Option<Instant>,
    /// User chose to let this idle stretch lapse.
    released: bool,
    /// Opaque handle for the notifier (e.g. a Telegram message id).
    pub notice: Option<String>,
}

/// Read-only snapshot for endpoints and notifications.
#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub model: String,
    /// Seconds until the entry lapses; negative once it has.
    pub expires_in_secs: Option<i64>,
    pub ttl_secs: Option<u64>,
    pub ttl_estimated: bool,
    pub prefix_tokens: u64,
    pub turns: u32,
    pub hits: u32,
    pub misses: u32,
    pub hit_ratio: Option<f64>,
    pub last_miss: Option<MissReason>,
    pub model_switches: u32,
    pub idle_secs: u64,
    pub keepalive_available: bool,
    pub keepalive_blocker: Option<&'static str>,
    pub armed: u32,
    pub pings_sent: u32,
    pub ping_read_tokens: u64,
    pub notice: Option<String>,
}

impl CacheSession {
    pub fn view(&self, now: Instant) -> SessionView {
        let expires_in_secs = self.expires_at.map(|e| {
            if e >= now {
                e.duration_since(now).as_secs() as i64
            } else {
                -(now.duration_since(e).as_secs() as i64)
            }
        });
        let judged = self.hits + self.misses;
        SessionView {
            id: self.id.clone(),
            label: self.label.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            expires_in_secs,
            ttl_secs: self.ttl.map(|t| t.as_secs()),
            ttl_estimated: self.ttl_estimated,
            prefix_tokens: self.prefix_tokens,
            turns: self.turns,
            hits: self.hits,
            misses: self.misses,
            hit_ratio: (judged > 0).then(|| self.hits as f64 / judged as f64),
            last_miss: self.last_miss,
            model_switches: self.model_switches,
            idle_secs: now.saturating_duration_since(self.last_request_at).as_secs(),
            keepalive_available: self.replay.is_some(),
            keepalive_blocker: self.keepalive_blocker,
            armed: self.armed,
            pings_sent: self.pings_sent,
            ping_read_tokens: self.ping_read_tokens,
            notice: self.notice.clone(),
        }
    }
}

/// Side effects the caller should carry out, produced by [`CacheSessions::tick`].
#[derive(Debug, Clone)]
pub enum CacheAction {
    /// The entry lapses within the warning lead and nothing will keep it warm.
    Warn(SessionView),
    /// Send this keepalive now; report back with [`CacheSessions::finish_ping`].
    Ping { session: SessionView, replay: Replay },
    /// A warned-about entry lapsed.
    Expired(SessionView),
}

/// A turn between dispatch and its usage report.
#[derive(Debug, Clone)]
struct PendingTurn {
    fingerprint: TurnFingerprint,
    label: String,
    client_payload: Arc<Value>,
    started_at: Instant,
    started_wall: SystemTime,
    tier: Option<String>,
}

/// What the backend that answered a turn looked like.
pub struct TurnOutcome<'a> {
    pub backend: &'a BackendTarget,
    pub usage: Option<&'a CachedUsage>,
    /// The exact upstream body, on the Anthropic direct path only; keepalives replay it.
    pub replay_body: Option<&'a Value>,
}

/// How a finished turn used the provider cache, for logging.
#[derive(Debug, Clone)]
pub struct TurnReport {
    pub session: String,
    pub label: String,
    pub miss: Option<MissReason>,
    /// Model of the previous turn, when this one changed it.
    pub previous_model: Option<String>,
    /// The backend that served the previous turn, when this one changed it.
    pub previous_backend: Option<BackendTarget>,
    /// Model switches so far in this conversation, including this turn's.
    pub model_switches: u32,
}

/// A conversation whose cache is still warm on the backend that wrote it.
#[derive(Debug, Clone)]
pub struct Affinity {
    pub session: String,
    pub label: String,
    pub backend: BackendTarget,
    /// Tokens a switch would re-cache.
    pub at_risk_tokens: u64,
    /// Time left on a known TTL; `None` for providers that state none.
    pub expires_in: Option<Duration>,
    /// The tier the router picked when this conversation was last routed.
    pub tier: Option<String>,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, CacheSession>,
    pending: HashMap<String, PendingTurn>,
}

/// Shared tracker; cheap to clone.
#[derive(Clone, Default)]
pub struct CacheSessions {
    inner: Arc<Mutex<Inner>>,
}

impl CacheSessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a turn at dispatch time; the cache TTL runs from here.
    pub fn begin_turn(&self, trace_id: &str, client_payload: &Value, label: &str, now: Instant) {
        let turn = PendingTurn {
            fingerprint: TurnFingerprint::of(client_payload),
            label: label.to_string(),
            client_payload: Arc::new(client_payload.clone()),
            started_at: now,
            started_wall: SystemTime::now(),
            tier: None,
        };
        let mut inner = self.inner.lock().unwrap();
        inner.pending.retain(|_, p| now.saturating_duration_since(p.started_at) < PENDING_TIMEOUT);
        inner.pending.insert(trace_id.to_string(), turn);
    }

    /// Records the tier the router picked for a begun turn.
    pub fn note_tier(&self, trace_id: &str, tier: &str) {
        if let Some(turn) = self.inner.lock().unwrap().pending.get_mut(trace_id) {
            turn.tier = Some(tier.to_string());
        }
    }

    /// Folds a finished turn into its session. `None` when the turn was never begun.
    ///
    /// A turn whose upstream reported no usage still refreshes the session's
    /// timing but is neither a hit nor a miss.
    pub fn finish_turn(&self, trace_id: &str, outcome: TurnOutcome<'_>, cfg: &WatchConfig) -> Option<TurnReport> {
        let mut inner = self.inner.lock().unwrap();
        let turn = inner.pending.remove(trace_id)?;
        let backend = outcome.backend;
        let ttl = turn_ttl(&backend.provider, &turn.client_payload);
        let fp = turn.fingerprint;

        let prev = inner.sessions.get(&fp.key);
        let read = outcome.usage.map(|u| u.cached_tokens).unwrap_or(0);
        let miss = match (outcome.usage, prev) {
            (None, _) => None,
            (Some(_), _) if read > 0 => None,
            (Some(_), None) => Some(MissReason::Cold),
            (Some(_), Some(p)) => Some(if p.expires_at.is_some_and(|e| turn.started_at > e) {
                MissReason::TtlExpired
            } else if backend.model != p.model {
                MissReason::ModelChanged
            } else if fp.tools_hash != p.tools_hash {
                MissReason::ToolsChanged
            } else if !fp.message_hashes.starts_with(&p.message_hashes) {
                MissReason::PrefixChanged
            } else {
                MissReason::Unexplained
            }),
        };

        let switched = prev.filter(|p| p.model != backend.model);
        let previous_model = switched.map(|p| p.model.clone());
        let previous_backend = switched.and_then(|p| p.last_backend.clone());
        let (replay, blocker) = match outcome.replay_body {
            Some(body) if ttl.is_some() => match keepalive_body(body) {
                Ok(b) => (
                    Some(Replay { url: backend.url.clone(), headers: backend.headers.clone(), body: Arc::new(b) }),
                    None,
                ),
                Err(why) => (None, Some(why)),
            },
            Some(_) => (None, Some("request has no cache_control breakpoint")),
            None => (None, Some("only the Anthropic direct path can be kept warm")),
        };

        let armed = match cfg.policy {
            KeepalivePolicy::Auto if replay.is_some() => cfg.max_pings,
            _ => 0,
        };

        let s = inner.sessions.entry(fp.key.clone()).or_insert_with(|| CacheSession {
            id: fp.key.clone(),
            label: String::new(),
            provider: String::new(),
            model: String::new(),
            ttl: None,
            ttl_estimated: false,
            last_request_at: turn.started_at,
            last_request_wall: turn.started_wall,
            expires_at: None,
            prefix_tokens: 0,
            last_prompt_tokens: 0,
            last_backend: None,
            last_tier: None,
            turns: 0,
            hits: 0,
            misses: 0,
            last_miss: None,
            model_switches: 0,
            tools_hash: 0,
            message_hashes: Vec::new(),
            replay: None,
            keepalive_blocker: None,
            armed: 0,
            pings_sent: 0,
            ping_read_tokens: 0,
            ping_in_flight: false,
            warned_for: None,
            expired_for: None,
            released: false,
            notice: None,
        });
        s.label = turn.label;
        if previous_model.is_some() {
            s.model_switches += 1;
        }
        s.provider = backend.provider.clone();
        s.model = backend.model.clone();
        s.last_backend = Some(backend.clone());
        if turn.tier.is_some() {
            s.last_tier = turn.tier;
        }
        s.ttl = ttl.map(|t| t.0);
        s.ttl_estimated = ttl.is_some_and(|t| t.1);
        s.last_request_at = turn.started_at;
        s.last_request_wall = turn.started_wall;
        s.expires_at = ttl.map(|(t, _)| turn.started_at + t);
        s.turns += 1;
        if let Some(u) = outcome.usage {
            s.prefix_tokens = u.cached_tokens + u.cache_write_tokens;
            s.last_prompt_tokens = u.prompt_tokens;
            if read > 0 {
                s.hits += 1;
            } else {
                s.misses += 1;
            }
            s.last_miss = miss;
        }
        s.tools_hash = fp.tools_hash;
        s.message_hashes = fp.message_hashes;
        s.replay = replay;
        s.keepalive_blocker = blocker;
        // A real turn starts a new idle stretch.
        s.armed = armed;
        s.pings_sent = 0;
        s.ping_in_flight = false;
        s.warned_for = None;
        s.expired_for = None;
        s.released = false;

        let report = TurnReport {
            session: fp.key.clone(),
            label: s.label.clone(),
            miss,
            previous_model,
            previous_backend,
            model_switches: s.model_switches,
        };
        Self::enforce_caps(&mut inner, &fp.key);
        Some(report)
    }

    /// The backend to keep this conversation on, if its cache is still warm
    /// and big enough that switching would cost a noticeable re-cache.
    pub fn affinity(&self, client_payload: &Value, now: Instant, cfg: &WatchConfig) -> Option<Affinity> {
        if !cfg.affinity {
            return None;
        }
        let key = TurnFingerprint::of(client_payload).key;
        let inner = self.inner.lock().unwrap();
        let s = inner.sessions.get(&key)?;
        let backend = s.last_backend.clone()?;
        let at_risk_tokens = s.prefix_tokens.max(s.last_prompt_tokens);
        if at_risk_tokens < cfg.affinity_min_tokens {
            return None;
        }
        let expires_in = match s.expires_at {
            Some(e) if e > now => Some(e.duration_since(now)),
            Some(_) => return None,
            None if now.saturating_duration_since(s.last_request_at) < cfg.affinity_window => None,
            None => return None,
        };
        Some(Affinity {
            session: s.id.clone(),
            label: s.label.clone(),
            backend,
            at_risk_tokens,
            expires_in,
            tier: s.last_tier.clone(),
        })
    }

    fn enforce_caps(inner: &mut Inner, keep: &str) {
        while inner.sessions.len() > MAX_SESSIONS {
            let oldest = inner
                .sessions
                .values()
                .filter(|s| s.id != keep)
                .min_by_key(|s| s.last_request_at)
                .map(|s| s.id.clone());
            match oldest {
                Some(id) => inner.sessions.remove(&id),
                None => break,
            };
        }
        let mut with_replay: Vec<(Instant, String)> = inner
            .sessions
            .values()
            .filter(|s| s.replay.is_some() && s.id != keep)
            .map(|s| (s.last_request_at, s.id.clone()))
            .collect();
        if with_replay.len() + 1 > MAX_REPLAYS {
            with_replay.sort();
            let excess = with_replay.len() + 1 - MAX_REPLAYS;
            for (_, id) in with_replay.into_iter().take(excess) {
                if let Some(s) = inner.sessions.get_mut(&id) {
                    s.replay = None;
                    s.armed = 0;
                    s.keepalive_blocker = Some("replay evicted: too many warm sessions");
                }
            }
        }
    }

    /// Advances the clock: returns the warnings, pings and expiries now due.
    pub fn tick(&self, now: Instant, cfg: &WatchConfig) -> Vec<CacheAction> {
        let mut inner = self.inner.lock().unwrap();
        inner.sessions.retain(|_, s| match s.expires_at {
            Some(e) => now.saturating_duration_since(e) < SESSION_RETENTION,
            None => now.saturating_duration_since(s.last_request_at) < SESSION_RETENTION,
        });
        let mut actions = Vec::new();
        for s in inner.sessions.values_mut() {
            let Some(expires_at) = s.expires_at else { continue };
            if s.prefix_tokens < cfg.min_prefix_tokens {
                continue;
            }
            if now >= expires_at {
                if s.warned_for == Some(expires_at) && s.expired_for != Some(expires_at) {
                    s.expired_for = Some(expires_at);
                    actions.push(CacheAction::Expired(s.view(now)));
                }
                continue;
            }
            let left = expires_at.duration_since(now);
            let will_ping = cfg.policy != KeepalivePolicy::Off && s.armed > 0 && s.replay.is_some() && !s.released;
            if will_ping {
                if left <= cfg.ping_lead && !s.ping_in_flight {
                    s.ping_in_flight = true;
                    let replay = s.replay.clone().expect("checked above");
                    actions.push(CacheAction::Ping { session: s.view(now), replay });
                }
            } else if left <= cfg.warn_lead && !s.released && s.warned_for != Some(expires_at) {
                s.warned_for = Some(expires_at);
                actions.push(CacheAction::Warn(s.view(now)));
            }
        }
        actions
    }

    /// Reports a keepalive's result. `started_at` is when the ping was sent;
    /// `usage: None` means it failed, which disarms the session rather than
    /// retrying every tick.
    pub fn finish_ping(&self, id: &str, usage: Option<&CachedUsage>, started_at: Instant) -> Option<SessionView> {
        let mut inner = self.inner.lock().unwrap();
        let s = inner.sessions.get_mut(id)?;
        s.ping_in_flight = false;
        match usage {
            Some(u) => {
                s.armed = s.armed.saturating_sub(1);
                s.pings_sent += 1;
                s.ping_read_tokens += u.cached_tokens;
                if u.cached_tokens + u.cache_write_tokens > 0
                    && let Some(ttl) = s.ttl
                {
                    s.expires_at = Some(started_at + ttl);
                }
            }
            None => {
                s.armed = 0;
                s.keepalive_blocker = Some("last keepalive failed; see rdr-proxy log");
            }
        }
        Some(s.view(started_at))
    }

    /// Lets the user keep a session warm for `pings` more keepalives this idle stretch.
    pub fn arm(&self, id: &str, pings: u32, now: Instant) -> Result<SessionView, &'static str> {
        let mut inner = self.inner.lock().unwrap();
        let s = inner.sessions.get_mut(id).ok_or("unknown session")?;
        if s.replay.is_none() {
            return Err(s.keepalive_blocker.unwrap_or("session cannot be kept warm"));
        }
        if s.expires_at.is_some_and(|e| now >= e) {
            return Err("cache already expired");
        }
        s.armed = pings;
        s.released = false;
        Ok(s.view(now))
    }

    /// Stops keepalives and warnings for the current idle stretch.
    pub fn release(&self, id: &str, now: Instant) -> Result<SessionView, &'static str> {
        let mut inner = self.inner.lock().unwrap();
        let s = inner.sessions.get_mut(id).ok_or("unknown session")?;
        s.armed = 0;
        s.released = true;
        Ok(s.view(now))
    }

    /// Stores the notifier's handle for a session (e.g. a message to edit later).
    pub fn set_notice(&self, id: &str, notice: Option<String>) {
        if let Some(s) = self.inner.lock().unwrap().sessions.get_mut(id) {
            s.notice = notice;
        }
    }

    /// Sessions sorted soonest-expiring first; sessions without a countdown last.
    pub fn views(&self, now: Instant) -> Vec<SessionView> {
        let inner = self.inner.lock().unwrap();
        let mut v: Vec<SessionView> = inner.sessions.values().map(|s| s.view(now)).collect();
        v.sort_by_key(|s| (s.expires_in_secs.map_or(1, |e| if e < 0 { 2 } else { 0 }), s.expires_in_secs.unwrap_or(i64::MAX)));
        v
    }

    pub fn get(&self, id: &str, now: Instant) -> Option<SessionView> {
        self.inner.lock().unwrap().sessions.get(id).map(|s| s.view(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn convo(extra_turns: usize, ttl: Option<&str>) -> Value {
        let mut cc = json!({ "type": "ephemeral" });
        if let Some(t) = ttl {
            cc["ttl"] = json!(t);
        }
        let mut messages = vec![json!({ "role": "user", "content": "fix the build" })];
        for i in 0..extra_turns {
            messages.push(json!({ "role": "assistant", "content": format!("step {}", i) }));
            messages.push(json!({ "role": "user", "content": format!("more {}", i) }));
        }
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64000,
            "stream": true,
            "system": [{ "type": "text", "text": "You are careful.", "cache_control": cc }],
            "tools": [{ "name": "bash", "input_schema": { "type": "object" } }],
            "messages": messages,
        })
    }

    fn usage(read: u64, write: u64) -> CachedUsage {
        CachedUsage { prompt_tokens: read + write + 10, cached_tokens: read, cache_write_tokens: write, completion_tokens: 5 }
    }

    trait WithPrompt {
        fn with_prompt(self, n: u64) -> Self;
    }
    impl WithPrompt for CachedUsage {
        fn with_prompt(mut self, n: u64) -> Self {
            self.prompt_tokens = n;
            self
        }
    }

    fn cfg() -> WatchConfig {
        WatchConfig { min_prefix_tokens: 0, ..WatchConfig::default() }
    }

    fn backend(provider: &str, model: &str) -> BackendTarget {
        BackendTarget {
            name: model.into(),
            provider: provider.into(),
            url: format!("https://{}.example/v1", provider.replace(' ', "_")),
            model: model.into(),
            headers: HeaderMap::new(),
        }
    }

    fn anthropic() -> BackendTarget {
        backend("Anthropic Direct", "claude-opus-5-5")
    }

    fn run_on(t: &CacheSessions, id: &str, body: &Value, u: CachedUsage, at: Instant, b: &BackendTarget, c: &WatchConfig) -> TurnReport {
        t.begin_turn(id, body, "claude", at);
        let replay = (b.provider == "Anthropic Direct").then_some(body);
        t.finish_turn(id, TurnOutcome { backend: b, usage: Some(&u), replay_body: replay }, c).unwrap()
    }

    fn run_turn(t: &CacheSessions, id: &str, body: &Value, u: CachedUsage, at: Instant, c: &WatchConfig) -> Option<MissReason> {
        t.begin_turn(id, body, "claude", at);
        let b = anthropic();
        t.finish_turn(id, TurnOutcome { backend: &b, usage: Some(&u), replay_body: Some(body) }, c).unwrap().miss
    }

    #[test]
    fn fingerprint_key_is_stable_as_the_conversation_grows() {
        let a = TurnFingerprint::of(&convo(0, None));
        let b = TurnFingerprint::of(&convo(3, None));
        assert_eq!(a.key, b.key);
        assert!(b.message_hashes.starts_with(&a.message_hashes));
    }

    #[test]
    fn ttl_comes_from_breakpoints_on_the_direct_path_only() {
        assert_eq!(turn_ttl("Anthropic Direct", &convo(0, None)), Some((Duration::from_secs(300), false)));
        assert_eq!(turn_ttl("Anthropic Direct", &convo(0, Some("1h"))), Some((Duration::from_secs(3600), false)));
        let mut bare = convo(0, None);
        bare["system"] = json!("no breakpoints");
        assert_eq!(turn_ttl("Anthropic Direct", &bare), None);
        assert_eq!(turn_ttl("DeepSeek Direct", &convo(0, None)), None);
        assert_eq!(turn_ttl("OpenAI Direct", &bare).map(|t| t.1), Some(true));
    }

    #[test]
    fn keepalive_body_drops_streaming_and_zeroes_output() {
        let b = keepalive_body(&convo(1, None)).unwrap();
        assert_eq!(b["max_tokens"], 0);
        assert!(b.get("stream").is_none());
        assert_eq!(b["system"], convo(1, None)["system"], "prefix untouched");

        let mut thinking = convo(0, None);
        thinking["thinking"] = json!({ "type": "enabled", "budget_tokens": 2048 });
        assert!(keepalive_body(&thinking).is_err());
        let mut adaptive = convo(0, None);
        adaptive["thinking"] = json!({ "type": "adaptive" });
        assert_eq!(keepalive_body(&adaptive).unwrap()["thinking"]["type"], "adaptive");
        let mut forced = convo(0, None);
        forced["tool_choice"] = json!({ "type": "any" });
        assert!(keepalive_body(&forced).is_err());
    }

    #[test]
    fn misses_are_attributed() {
        let t = CacheSessions::new();
        let c = cfg();
        let t0 = Instant::now();
        assert_eq!(run_turn(&t, "a", &convo(0, None), usage(0, 30_000), t0, &c), Some(MissReason::Cold));
        assert_eq!(run_turn(&t, "b", &convo(1, None), usage(30_000, 100), t0 + Duration::from_secs(60), &c), None);

        // Lapsed: next turn starts more than 5 minutes after the last one.
        let late = t0 + Duration::from_secs(60 + 301);
        assert_eq!(run_turn(&t, "c", &convo(2, None), usage(0, 30_000), late, &c), Some(MissReason::TtlExpired));

        let mut tools = convo(3, None);
        tools["tools"] = json!([{ "name": "kicad_drc", "input_schema": {} }]);
        assert_eq!(run_turn(&t, "d", &tools, usage(0, 30_000), late + Duration::from_secs(5), &c), Some(MissReason::ToolsChanged));

        let mut edited = tools.clone();
        edited["messages"][1]["content"] = json!("rewritten");
        assert_eq!(run_turn(&t, "e", &edited, usage(0, 30_000), late + Duration::from_secs(10), &c), Some(MissReason::PrefixChanged));

        let v = t.views(late + Duration::from_secs(15));
        assert_eq!(v.len(), 1, "one conversation");
        assert_eq!((v[0].hits, v[0].misses, v[0].turns), (1, 4, 5));
    }

    #[test]
    fn ask_policy_warns_once_then_reports_expiry() {
        let t = CacheSessions::new();
        let c = cfg();
        let t0 = Instant::now();
        run_turn(&t, "a", &convo(0, None), usage(0, 30_000), t0, &c);
        assert!(t.tick(t0 + Duration::from_secs(100), &c).is_empty(), "too early");
        let warn = t.tick(t0 + Duration::from_secs(215), &c);
        assert!(matches!(warn.as_slice(), [CacheAction::Warn(v)] if v.expires_in_secs == Some(85)));
        assert!(t.tick(t0 + Duration::from_secs(220), &c).is_empty(), "warns once");
        assert!(matches!(t.tick(t0 + Duration::from_secs(301), &c).as_slice(), [CacheAction::Expired(_)]));
        assert!(t.tick(t0 + Duration::from_secs(302), &c).is_empty());
    }

    #[test]
    fn armed_session_pings_within_budget_and_refreshes() {
        let t = CacheSessions::new();
        let c = cfg();
        let t0 = Instant::now();
        run_turn(&t, "a", &convo(0, None), usage(0, 30_000), t0, &c);
        let id = t.views(t0)[0].id.clone();
        t.arm(&id, 2, t0 + Duration::from_secs(215)).unwrap();

        let mut now = t0 + Duration::from_secs(281);
        for round in 0..2 {
            let acts = t.tick(now, &c);
            let [CacheAction::Ping { replay, .. }] = acts.as_slice() else { panic!("round {round}: {acts:?}") };
            assert_eq!(replay.body["max_tokens"], 0);
            assert!(t.tick(now, &c).is_empty(), "one ping in flight at a time");
            let v = t.finish_ping(&id, Some(&usage(30_000, 0)), now).unwrap();
            assert_eq!(v.expires_in_secs, Some(300), "read refreshes the TTL from the ping's start");
            now += Duration::from_secs(281);
        }
        // Budget spent: back to warning.
        assert!(matches!(t.tick(now, &c).as_slice(), [CacheAction::Warn(v)] if v.pings_sent == 2));
    }

    #[test]
    fn auto_policy_rearms_after_every_real_turn() {
        let t = CacheSessions::new();
        let c = WatchConfig { policy: KeepalivePolicy::Auto, max_pings: 1, ..cfg() };
        let t0 = Instant::now();
        run_turn(&t, "a", &convo(0, None), usage(0, 30_000), t0, &c);
        assert_eq!(t.views(t0)[0].armed, 1);
        let id = t.views(t0)[0].id.clone();
        t.tick(t0 + Duration::from_secs(281), &c);
        t.finish_ping(&id, Some(&usage(30_000, 0)), t0 + Duration::from_secs(281));
        assert_eq!(t.views(t0)[0].armed, 0);
        run_turn(&t, "b", &convo(1, None), usage(30_000, 50), t0 + Duration::from_secs(400), &c);
        assert_eq!(t.views(t0)[0].armed, 1);
    }

    #[test]
    fn failed_ping_disarms_instead_of_retrying() {
        let t = CacheSessions::new();
        let c = cfg();
        let t0 = Instant::now();
        run_turn(&t, "a", &convo(0, None), usage(0, 30_000), t0, &c);
        let id = t.views(t0)[0].id.clone();
        t.arm(&id, 3, t0).unwrap();
        let now = t0 + Duration::from_secs(285);
        assert!(matches!(t.tick(now, &c).as_slice(), [CacheAction::Ping { .. }]));
        let v = t.finish_ping(&id, None, now).unwrap();
        assert_eq!((v.armed, v.pings_sent), (0, 0));
        assert!(matches!(t.tick(now + Duration::from_secs(5), &c).as_slice(), [CacheAction::Warn(_)]));
    }

    #[test]
    fn release_silences_the_idle_stretch() {
        let t = CacheSessions::new();
        let c = cfg();
        let t0 = Instant::now();
        run_turn(&t, "a", &convo(0, None), usage(0, 30_000), t0, &c);
        let id = t.views(t0)[0].id.clone();
        t.release(&id, t0).unwrap();
        assert!(t.tick(t0 + Duration::from_secs(250), &c).is_empty());
        assert!(t.tick(t0 + Duration::from_secs(301), &c).is_empty(), "no expiry notice without a warning");
    }

    #[test]
    fn affinity_keeps_a_warm_conversation_on_its_backend() {
        let t = CacheSessions::new();
        let c = WatchConfig::default();
        let t0 = Instant::now();
        let ds = backend("DeepSeek Direct", "deepseek-chat");
        run_on(&t, "a", &convo(0, None), usage(0, 0).with_prompt(30_000), t0, &ds, &c);

        let a = t.affinity(&convo(1, None), t0 + Duration::from_secs(60), &c).expect("warm");
        assert_eq!(a.backend.model, "deepseek-chat");
        assert_eq!(a.at_risk_tokens, 30_000, "implicit caches count the whole prompt");
        assert!(a.expires_in.is_none(), "DeepSeek states no TTL");
        assert!(t.affinity(&convo(1, None), t0 + Duration::from_secs(601), &c).is_none(), "window over");

        // A known TTL decides instead of the window.
        let t2 = CacheSessions::new();
        run_on(&t2, "b", &convo(0, None), usage(0, 30_000), t0, &anthropic(), &c);
        assert_eq!(t2.affinity(&convo(1, None), t0 + Duration::from_secs(200), &c).unwrap().expires_in, Some(Duration::from_secs(100)));
        assert!(t2.affinity(&convo(1, None), t0 + Duration::from_secs(301), &c).is_none(), "expired");
    }

    #[test]
    fn affinity_remembers_the_routed_tier() {
        let t = CacheSessions::new();
        let c = WatchConfig::default();
        let t0 = Instant::now();
        let ds = backend("DeepSeek Direct", "deepseek-chat");
        t.begin_turn("a", &convo(0, None), "pi", t0);
        t.note_tier("a", "normal");
        let u = usage(0, 0).with_prompt(30_000);
        t.finish_turn("a", TurnOutcome { backend: &ds, usage: Some(&u), replay_body: None }, &c);
        assert_eq!(t.affinity(&convo(1, None), t0, &c).unwrap().tier.as_deref(), Some("normal"));

        // A turn with an explicit model records no tier and keeps the last one.
        run_on(&t, "b", &convo(1, None), u, t0, &ds, &c);
        assert_eq!(t.affinity(&convo(2, None), t0, &c).unwrap().tier.as_deref(), Some("normal"));
    }

    #[test]
    fn affinity_ignores_small_prompts_and_can_be_disabled() {
        let t = CacheSessions::new();
        let t0 = Instant::now();
        let c = WatchConfig::default();
        run_on(&t, "a", &convo(0, None), usage(0, 0).with_prompt(2_000), t0, &anthropic(), &c);
        assert!(t.affinity(&convo(1, None), t0, &c).is_none());
        run_on(&t, "b", &convo(1, None), usage(0, 30_000), t0, &anthropic(), &c);
        assert!(t.affinity(&convo(2, None), t0, &WatchConfig { affinity: false, ..c }).is_none());
    }

    #[test]
    fn report_names_the_model_a_switch_left() {
        let t = CacheSessions::new();
        let c = WatchConfig::default();
        let t0 = Instant::now();
        run_on(&t, "a", &convo(0, None), usage(0, 0).with_prompt(30_000), t0, &backend("DeepSeek Direct", "deepseek-chat"), &c);
        let r = run_on(&t, "b", &convo(1, None), usage(0, 0).with_prompt(31_000), t0 + Duration::from_secs(5), &backend("Groq Cloud", "llama"), &c);
        assert_eq!(r.miss, Some(MissReason::ModelChanged));
        assert_eq!(r.previous_model.as_deref(), Some("deepseek-chat"));
        assert_eq!(r.previous_backend.map(|b| b.model).as_deref(), Some("deepseek-chat"));
        assert_eq!(r.model_switches, 1);
        let r = run_on(&t, "c", &convo(2, None), usage(0, 0).with_prompt(32_000), t0 + Duration::from_secs(9), &backend("Groq Cloud", "llama"), &c);
        assert_eq!(r.previous_model, None, "same model is not a switch");
        assert_eq!(r.model_switches, 1);
    }

    #[test]
    fn small_prefixes_are_not_worth_a_warning() {
        let t = CacheSessions::new();
        let c = WatchConfig { min_prefix_tokens: 20_000, ..cfg() };
        let t0 = Instant::now();
        run_turn(&t, "a", &convo(0, None), usage(0, 2_000), t0, &c);
        assert!(t.tick(t0 + Duration::from_secs(250), &c).is_empty());
    }

    #[test]
    fn unarmable_sessions_explain_why() {
        let t = CacheSessions::new();
        let c = cfg();
        let t0 = Instant::now();
        let mut body = convo(0, None);
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": 2048 });
        run_turn(&t, "a", &body, usage(0, 30_000), t0, &c);
        let v = &t.views(t0)[0];
        assert!(!v.keepalive_available);
        assert!(t.arm(&v.id, 3, t0).unwrap_err().contains("extended thinking"));
    }
}
