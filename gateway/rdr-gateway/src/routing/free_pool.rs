//! Capability-aware model roster: every model laya may route to, free or paid,
//! from any provider.
//!
//! Each model is described by what it can do, never by brand, and each
//! request gets the subset that can serve it, best first. A TOML file at
//! `LAYA_MODELS_FILE` (default `$XDG_CONFIG_HOME/laya/models.toml`; the older
//! `free_pool.toml` is read when it is absent):
//!
//! ```toml
//! [[model]]
//! id = "magistral-medium-latest"  # pool alias or any explicit model id
//! class = "reasoning"   # lite | standard (default) | reasoning
//! cost = "paid"         # free | paid; inferred from the id when omitted
//! tools = true          # can it return tool calls?
//! context = 262144      # usable input tokens
//! quality = 80          # 0-100, higher is tried first
//! ```
//!
//! A tier asks for a class ([`Want::for_tier`]). The chain is that class
//! first, free before paid, then by quality; other classes follow as
//! fallbacks so a request degrades instead of failing ([`Want::band`]).
//!
//! Static filtering happens here (tools, context). Quotas, cooldowns and dead
//! keys are filtered later by the proxy's circuit breaker, so a quota-limited
//! entry simply drops out and the next best one serves the turn.
//!
//! A missing file uses [`default_pool`]; an invalid one is logged and also
//! falls back to it. `rdr-sync` adds tool-capable OpenRouter `:free` models
//! in a separate file ([`discovered_path`]) at [`DISCOVERED_QUALITY`]; an id in
//! the hand-written file always wins. Restart rdr-proxy after editing.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::OnceLock;
use tracing::warn;

use crate::credentials::{backend_cooldown_key, budget::estimate_tokens};
use crate::providers::{gemini, groq, iaedu, openrouter, resolve_explicit_model, BackendTarget};

/// How capable a model is, independent of who serves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// Small and fast: quick questions, small edits.
    Lite,
    /// General workhorse.
    #[default]
    Standard,
    /// Deep thinking: hard debugging, architecture.
    Reasoning,
}

/// Whether a request costs money. Free sorts first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Cost {
    Free,
    Paid,
}

/// Pool aliases that name a zero-cost credential ([`resolve_pool_id`]).
const FREE_ALIASES: &[&str] = &["iaedu", "gemini-free", "gemini-lite-free", "groq-free", "openrouter-free", "gemma-free"];

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolEntry {
    pub id: String,
    #[serde(default)]
    pub class: Class,
    /// `None` infers it from the id ([`PoolEntry::cost`]).
    #[serde(default)]
    pub cost: Option<Cost>,
    pub tools: bool,
    pub context: u64,
    pub quality: u8,
}

impl PoolEntry {
    /// Declared cost, else free only for free aliases and OpenRouter's
    /// `:free` models. Anything else is assumed billable, so a model added
    /// without `cost` never jumps ahead of the free ones.
    pub fn cost(&self) -> Cost {
        self.cost.unwrap_or({
            let free = FREE_ALIASES.contains(&self.id.as_str()) || self.id.ends_with(":free") || self.id == "openrouter/free";
            if free { Cost::Free } else { Cost::Paid }
        })
    }
}

/// What a tier asks of the roster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Want {
    pub class: Class,
    /// Entries of `class` below this quality rank after those above it.
    pub min_quality: u8,
}

/// `heavy`/`pro` take only the strongest reasoning models first.
pub const HEAVY_MIN_QUALITY: u8 = 85;

impl Want {
    /// Tier names as the classifier and clients send them. Unknown tiers and
    /// explicit-model fallbacks get the standard class.
    pub fn for_tier(tier: &str) -> Self {
        let (class, min_quality) = match tier {
            "free" | "flash_lite" | "local" => (Class::Lite, 0),
            "brain" | "reasoning" | "thinking" => (Class::Reasoning, 0),
            "heavy" | "pro" => (Class::Reasoning, HEAVY_MIN_QUALITY),
            _ => (Class::Standard, 0),
        };
        Self { class, min_quality }
    }

    /// Classes in the order they serve this want: the asked class, then the
    /// nearest cheaper one, then the remaining one.
    fn fallback(self) -> [Class; 3] {
        match self.class {
            Class::Lite => [Class::Lite, Class::Standard, Class::Reasoning],
            Class::Standard => [Class::Standard, Class::Lite, Class::Reasoning],
            Class::Reasoning => [Class::Reasoning, Class::Standard, Class::Lite],
        }
    }

    /// Sort band of an entry: 0 = asked class at or above the quality floor,
    /// 1 = asked class below it, then 2 and 4 for the fallback classes.
    pub fn band(self, e: &PoolEntry) -> usize {
        let pos = self.fallback().iter().position(|c| *c == e.class).unwrap_or(2);
        pos * 2 + usize::from(pos == 0 && e.quality < self.min_quality)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolFile {
    #[serde(default)]
    model: Vec<PoolEntry>,
}

fn entry(id: &str, tools: bool, context: u64, quality: u8) -> PoolEntry {
    PoolEntry { id: id.into(), class: Class::Standard, cost: None, tools, context, quality }
}

fn classed(class: Class, id: &str, tools: bool, context: u64, quality: u8) -> PoolEntry {
    PoolEntry { class, ..entry(id, tools, context, quality) }
}

/// The built-in roster. Quality is a ranking, not a benchmark score; entries
/// whose credentials are missing are simply skipped.
pub fn default_pool() -> Vec<PoolEntry> {
    use Class::{Lite, Reasoning, Standard};
    vec![
        // Free.
        // IAedu rate-limits unpredictably, so it backs up the free APIs rather than leading.
        classed(Standard, "iaedu", false, 128_000, 55),
        classed(Standard, "gemini-free", true, 1_000_000, 75),
        // Groq's 8k TPM free quota caps usable input well below the model window.
        classed(Standard, "groq-free", true, 7_000, 65),
        classed(Lite, "gemini-lite-free", true, 1_000_000, 60),
        // A router: it may hand chat to a non-chat model (seen: a safety classifier),
        // so it sits below the concrete models rdr-sync discovers.
        classed(Standard, "openrouter-free", true, 128_000, 30),
        classed(Lite, "gemma-free", true, 128_000, 45),
        // Paid.
        classed(Standard, "gemini-paid", true, 1_000_000, 80),
        classed(Standard, "deepseek-chat", true, 64_000, 70),
        classed(Reasoning, "deepseek-reasoner", true, 64_000, 75),
        classed(Lite, "ministral-8b-latest", true, 262_144, 50),
        classed(Standard, "mistral-small-latest", true, 262_144, 65),
        classed(Reasoning, "magistral-medium-latest", true, 262_144, 80),
        classed(Reasoning, "mistral-large-4", true, 1_048_576, 88),
        classed(Reasoning, "do/inference-router", true, 128_000, 85),
        classed(Reasoning, "anthropic/claude-sonnet-4.5", true, 200_000, 92),
    ]
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|c| c.join("laya"))
}

/// `LAYA_MODELS_FILE` (or the older `LAYA_FREE_POOL_FILE`), else
/// `$XDG_CONFIG_HOME/laya/models.toml` (`~/.config` fallback), else the older
/// `free_pool.toml` beside it when only that one exists.
pub fn pool_path() -> Option<PathBuf> {
    for var in ["LAYA_MODELS_FILE", "LAYA_FREE_POOL_FILE"] {
        if let Ok(p) = std::env::var(var) {
            return (!p.is_empty()).then(|| p.into());
        }
    }
    let dir = config_dir()?;
    let models = dir.join("models.toml");
    let legacy = dir.join("free_pool.toml");
    Some(if !models.exists() && legacy.exists() { legacy } else { models })
}

pub fn parse_pool(text: &str) -> Result<Vec<PoolEntry>, String> {
    let file: PoolFile = toml::from_str(text).map_err(|e| e.to_string())?;
    if file.model.is_empty() {
        return Err("no [[model]] entries".into());
    }
    if let Some(e) = file.model.iter().find(|e| e.quality > 100) {
        return Err(format!("{}: quality {} is above 100", e.id, e.quality));
    }
    Ok(file.model)
}

/// `LAYA_FREE_POOL_DISCOVERED`, else `$XDG_DATA_HOME/laya/free_pool.discovered.toml`
/// (`~/.local/share` fallback). Written by `rdr-sync`; never edited by hand.
pub fn discovered_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LAYA_FREE_POOL_DISCOVERED") {
        return (!p.is_empty()).then(|| p.into());
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("laya/free_pool.discovered.toml"))
}

/// Quality given to discovered entries: below every hand-ranked default.
pub const DISCOVERED_QUALITY: u8 = 40;

fn read_pool(path: &std::path::Path) -> Result<Vec<PoolEntry>, String> {
    std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| parse_pool(&t))
}

/// Appends discovered entries whose id the base pool does not already list.
pub fn merge_discovered(mut base: Vec<PoolEntry>, discovered: Vec<PoolEntry>) -> Vec<PoolEntry> {
    for d in discovered {
        if !base.iter().any(|b| b.id == d.id) {
            base.push(d);
        }
    }
    base
}

pub fn load_pool() -> Vec<PoolEntry> {
    let base = match pool_path().filter(|p| p.exists()) {
        None => default_pool(),
        Some(path) => read_pool(&path).unwrap_or_else(|e| {
            warn!("free pool: {}: {e}; using built-in pool", path.display());
            default_pool()
        }),
    };
    let discovered = match discovered_path().filter(|p| p.exists()) {
        None => Vec::new(),
        Some(path) => read_pool(&path).unwrap_or_else(|e| {
            warn!("free pool: {}: {e}; ignoring discovered entries", path.display());
            Vec::new()
        }),
    };
    merge_discovered(base, discovered)
}

/// `LAYA_MODEL_POLICY_FILE`, else `$XDG_CONFIG_HOME/laya/model_policy.toml`.
pub fn policy_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LAYA_MODEL_POLICY_FILE") {
        return (!p.is_empty()).then(|| p.into());
    }
    Some(config_dir()?.join("model_policy.toml"))
}

/// Persistent blacklist / whitelist policy for pool routing.
///
/// Patterns support exact match (case-insensitive) and `*` wildcards
/// (e.g. `thinkingmachines/*`, `*:free`, `*nemotron*`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelPolicy {
    #[serde(default)]
    pub blacklist: BTreeSet<String>,
    #[serde(default)]
    pub whitelist: BTreeSet<String>,
}

/// Glob match supporting `*` wildcards (case-insensitive).
pub fn matches_pattern(pattern: &str, candidate: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    let c = candidate.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    if !p.contains('*') {
        return p == c;
    }
    let parts: Vec<&str> = p.split('*').collect();
    let mut rest = c.as_str();
    if let Some(first) = parts.first()
        && !first.is_empty()
    {
        let Some(after) = rest.strip_prefix(first) else {
            return false;
        };
        rest = after;
    }
    for middle in &parts[1..parts.len().saturating_sub(1)] {
        if middle.is_empty() {
            continue;
        }
        let Some(pos) = rest.find(middle) else {
            return false;
        };
        rest = &rest[pos + middle.len()..];
    }
    if let Some(last) = parts.last()
        && parts.len() > 1
        && !last.is_empty()
    {
        return rest.ends_with(last);
    }
    true
}

impl ModelPolicy {
    pub fn is_blacklisted(&self, id: &str, resolved_model: Option<&str>) -> bool {
        self.blacklist.iter().any(|pat| {
            matches_pattern(pat, id)
                || resolved_model.is_some_and(|m| matches_pattern(pat, m))
        })
    }

    pub fn is_whitelisted(&self, id: &str, resolved_model: Option<&str>) -> bool {
        if self.whitelist.is_empty() {
            return true;
        }
        self.whitelist.iter().any(|pat| {
            matches_pattern(pat, id)
                || resolved_model.is_some_and(|m| matches_pattern(pat, m))
        })
    }

    /// Returns `Some("blacklisted")` or `Some("not whitelisted")` when blocked.
    pub fn blocks(&self, id: &str, resolved_model: Option<&str>) -> Option<&'static str> {
        if self.is_blacklisted(id, resolved_model) {
            return Some("blacklisted");
        }
        if !self.is_whitelisted(id, resolved_model) {
            return Some("not whitelisted");
        }
        None
    }
}

pub fn load_policy() -> ModelPolicy {
    let Some(path) = policy_path().filter(|p| p.exists()) else {
        return ModelPolicy::default();
    };
    match std::fs::read_to_string(&path).and_then(|s| toml::from_str::<ModelPolicy>(&s).map_err(std::io::Error::other)) {
        Ok(policy) => policy,
        Err(e) => {
            warn!("model policy: {}: {e}; using empty policy", path.display());
            ModelPolicy::default()
        }
    }
}

pub fn save_policy(policy: &ModelPolicy) -> Result<PathBuf, String> {
    let path = policy_path().ok_or_else(|| "cannot resolve model_policy.toml path".to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let body = toml::to_string_pretty(policy).map_err(|e| e.to_string())?;
    std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// The pool, loaded once per process.
pub fn pool() -> &'static [PoolEntry] {
    static POOL: OnceLock<Vec<PoolEntry>> = OnceLock::new();
    POOL.get_or_init(load_pool)
}

/// Pool aliases name the zero-cost credential explicitly; anything else is an
/// explicit model id (e.g. an OpenRouter `:free` slug).
pub fn resolve_pool_id(id: &str, creds: &HashMap<String, String>) -> Option<BackendTarget> {
    match id {
        "iaedu" => iaedu::iaedu_model(creds),
        "gemini-free" => gemini::gemini_flash_free(creds),
        "gemini-lite-free" => gemini::gemini_flash_lite(creds),
        "groq-free" => groq::groq_free(creds),
        "openrouter-free" => openrouter::openrouter_free(creds),
        "gemma-free" => gemini::gemini_free_custom(creds, "gemma-4-26b-a4b-it"),
        // The billed key's workhorse; a bare `gemini-*` id would also prefer
        // that key, so the alias only names it.
        "gemini-paid" => gemini::gemini_flash_paid(creds, None),
        // `:free` slugs exist only on OpenRouter; the explicit router would send
        // `google/…` or `openai/…` prefixes to a direct (possibly paid) key.
        slug if slug.ends_with(":free") => openrouter::openrouter_model(creds, slug),
        other => resolve_explicit_model(other, creds),
    }
}

/// A backend's input window in tokens, for deciding whether it can take a prompt
/// another backend refused as too long. The roster's declared `context` wins; a
/// backend outside the roster falls back to the estimate from its model name.
pub fn context_window(backend: &BackendTarget, creds: &HashMap<String, String>) -> usize {
    window_in(pool(), backend, creds)
}

fn window_in(pool: &[PoolEntry], backend: &BackendTarget, creds: &HashMap<String, String>) -> usize {
    pool.iter()
        .find(|e| resolve_pool_id(&e.id, creds).is_some_and(|b| b.url == backend.url && b.model == backend.model))
        .map_or_else(|| super::get_model_context_thresholds(&backend.model).1 / 4, |e| e.context as usize)
}

/// What a request requires of a backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Needs {
    pub tools: bool,
    pub tokens: u64,
}

impl Needs {
    pub fn of(payload: &Value) -> Self {
        let tools = payload.get("tools").and_then(|t| t.as_array()).is_some_and(|t| !t.is_empty());
        Self { tools, tokens: estimate_tokens(payload) }
    }
}

/// Eligible backends best-first for `want`, plus a reason for every entry
/// left out. Order: [`Want::band`], then free before paid, then quality.
pub fn select(
    entries: &[PoolEntry],
    creds: &HashMap<String, String>,
    want: Want,
    needs: Needs,
) -> (Vec<BackendTarget>, Vec<String>) {
    select_with_policy(entries, creds, want, needs, &ModelPolicy::default())
}

/// Like [`select`], also enforcing `policy` (blacklist / whitelist).
pub fn select_with_policy(
    entries: &[PoolEntry],
    creds: &HashMap<String, String>,
    want: Want,
    needs: Needs,
    policy: &ModelPolicy,
) -> (Vec<BackendTarget>, Vec<String>) {
    let mut ranked: Vec<&PoolEntry> = entries.iter().collect();
    ranked.sort_by_key(|e| (want.band(e), e.cost(), std::cmp::Reverse(e.quality)));
    let mut chain: Vec<BackendTarget> = Vec::new();
    let mut skipped = Vec::new();
    for e in ranked {
        if policy.is_blacklisted(&e.id, None) {
            skipped.push(format!("{} (blacklisted)", e.id));
            continue;
        }
        if needs.tools && !e.tools {
            skipped.push(format!("{} (no tools)", e.id));
            continue;
        }
        if needs.tokens > e.context {
            skipped.push(format!("{} (context {}k < {}k)", e.id, e.context / 1000, needs.tokens.div_ceil(1000)));
            continue;
        }
        let Some(target) = resolve_pool_id(&e.id, creds) else {
            let reason = policy.blocks(&e.id, None).unwrap_or("no credentials");
            skipped.push(format!("{} ({reason})", e.id));
            continue;
        };
        if let Some(reason) = policy.blocks(&e.id, Some(&target.model)) {
            skipped.push(format!("{} ({reason})", e.id));
            continue;
        }
        if !chain.iter().any(|b| backend_cooldown_key(b) == backend_cooldown_key(&target)) {
            chain.push(target);
        }
    }
    (chain, skipped)
}

/// The failover chain for `tier`: [`select`] over the configured [`pool`].
pub fn tier_chain(tier: &str, creds: &HashMap<String, String>, needs: Needs) -> (Vec<BackendTarget>, Vec<String>) {
    select(pool(), creds, Want::for_tier(tier), needs)
}

/// The failover chain for `tier` with an explicit [`ModelPolicy`].
pub fn tier_chain_with_policy(
    tier: &str,
    creds: &HashMap<String, String>,
    needs: Needs,
    policy: &ModelPolicy,
) -> (Vec<BackendTarget>, Vec<String>) {
    select_with_policy(pool(), creds, Want::for_tier(tier), needs, policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn creds() -> HashMap<String, String> {
        [
            ("IAEDU_ENDPOINT", "https://api.example/agent/p/stream"),
            ("IAEDU_API_KEY", "sk-usr-test"),
            ("IAEDU_CHANNEL_ID", "cmchannel"),
            ("GEMINI_API_KEY", "gem-test"),
            ("GROQ_API_KEY", "gsk-test"),
            ("OPENROUTER_API_KEY", "sk-or-test"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    /// Free keys plus paid DeepSeek, Mistral and Gemini.
    fn with_paid() -> HashMap<String, String> {
        let mut c = creds();
        c.insert("DEEPSEEK_API_KEY".into(), "sk-ds".into());
        c.insert("MISTRAL_API_KEY".into(), "sk-ms".into());
        c.insert("GEMINI_API_KEY_PAID".into(), "gem-paid".into());
        c
    }

    fn models(chain: &[BackendTarget]) -> Vec<&str> {
        chain.iter().map(|b| b.model.as_str()).collect()
    }

    fn chain(tier: &str, c: &HashMap<String, String>, tools: bool) -> Vec<BackendTarget> {
        select(&default_pool(), c, Want::for_tier(tier), Needs { tools, tokens: 500 }).0
    }

    #[test]
    fn chat_turn_gets_best_model_first() {
        let (chain, skipped) = select(&default_pool(), &creds(), Want::for_tier("normal"), Needs { tools: false, tokens: 500 });
        assert_eq!(models(&chain)[0], "gemini-3.5-flash");
        // Chat-only IAedu still backs up chat turns, just after the free APIs.
        let at = chain.iter().position(|b| b.provider == iaedu::PROVIDER).expect("iaedu in chat chain");
        assert!(at >= 2, "{:?}", models(&chain));
        assert!(skipped.iter().all(|s| s.ends_with("(no credentials)")), "{skipped:?}");
    }

    #[test]
    fn tool_turn_skips_chat_only_models() {
        let (chain, skipped) = select(&default_pool(), &creds(), Want::for_tier("normal"), Needs { tools: true, tokens: 500 });
        assert!(chain.iter().all(|b| b.provider != iaedu::PROVIDER));
        assert_eq!(chain[0].model, "gemini-3.5-flash");
        assert!(skipped.contains(&"iaedu (no tools)".to_string()));
    }

    #[test]
    fn large_context_keeps_only_large_windows() {
        let (chain, skipped) = select(&default_pool(), &creds(), Want::for_tier("normal"), Needs { tools: true, tokens: 300_000 });
        assert_eq!(models(&chain), ["gemini-3.5-flash", "gemini-3.5-flash-lite"]);
        assert!(skipped.iter().any(|s| s.starts_with("groq-free (context 7k")));
    }

    #[test]
    fn the_declared_window_decides_whether_an_overflow_retry_is_worthwhile() {
        let mut c = creds();
        c.insert("MISTRAL_API_KEY".into(), "k".into());
        let pool = parse_pool(
            "[[model]]\nid = \"mistral-small-latest\"\ntools = true\ncontext = 100000\nquality = 90\n\
             [[model]]\nid = \"groq-free\"\ntools = true\ncontext = 200000\nquality = 50\n",
        )
        .unwrap();
        let window = |id: &str| window_in(&pool, &resolve_pool_id(id, &c).unwrap(), &c);
        assert_eq!(window("mistral-small-latest"), 100_000);
        // Reached through an alias: the backend's model id differs from the roster id.
        assert_eq!(window("groq-free"), 200_000);
    }

    #[test]
    fn a_backend_outside_the_roster_uses_the_name_estimate() {
        let c = creds();
        let backend = resolve_pool_id("groq-free", &c).unwrap();
        assert_eq!(window_in(&[], &backend, &c), crate::routing::get_model_context_thresholds(&backend.model).1 / 4);
    }

    #[test]
    fn missing_credentials_are_reported_not_fatal() {
        let mut c = creds();
        c.remove("GROQ_API_KEY");
        let (chain, skipped) = select(&default_pool(), &c, Want::for_tier("normal"), Needs { tools: true, tokens: 500 });
        assert!(chain.iter().all(|b| !b.url.contains("groq")));
        assert!(skipped.contains(&"groq-free (no credentials)".to_string()));
    }

    #[test]
    fn quality_orders_regardless_of_file_order() {
        let pool = parse_pool(
            "[[model]]\nid = \"openrouter-free\"\ntools = true\ncontext = 128000\nquality = 10\n\
             [[model]]\nid = \"gemini-free\"\ntools = true\ncontext = 1000000\nquality = 80\n",
        )
        .unwrap();
        let (chain, _) = select(&pool, &creds(), Want::for_tier("normal"), Needs { tools: true, tokens: 10 });
        assert_eq!(models(&chain), ["gemini-3.5-flash", "openrouter/free"]);
    }

    /// Paid only serves a class once every free model of it is unavailable,
    /// even when the paid one ranks higher.
    #[test]
    fn free_comes_before_paid_within_a_class() {
        let c = chain("normal", &with_paid(), true);
        let free_end = c.iter().position(|b| b.model == "gemini-3.8-flash").expect("paid gemini in chain");
        assert_eq!(c[0].model, "gemini-3.5-flash", "free quality 75 beats paid quality 80");
        assert!(c[..free_end].iter().all(|b| !b.name.contains("Student Grant")));
        assert!(models(&c[..free_end]).contains(&"openrouter/free"), "even the weakest free standard model goes first");
    }

    /// Classes, not brands: each tier draws its models from every provider.
    #[test]
    fn tiers_pick_by_class_across_providers() {
        let c = with_paid();
        assert_eq!(
            models(&chain("brain", &c, true))[..4],
            ["anthropic/claude-sonnet-4.5", "mistral-large-4", "magistral-medium-latest", "deepseek-reasoner"],
        );
        let lite = chain("free", &c, true);
        assert_eq!(models(&lite)[..3], ["gemini-3.5-flash-lite", "gemma-4-26b-a4b-it", "ministral-8b-latest"]);
        let normal = chain("normal", &c, true);
        let normal = models(&normal);
        assert!(normal.contains(&"mistral-small-latest") && normal.contains(&"deepseek-chat"));
    }

    /// `brain` keeps free-first; `heavy` first wants HEAVY_MIN_QUALITY, so a
    /// weak free reasoning model drops behind a strong paid one.
    #[test]
    fn heavy_takes_the_strongest_reasoning_models_first() {
        let pool = parse_pool(
            "[[model]]\nid = \"deepseek/deepseek-r1:free\"\nclass = \"reasoning\"\ntools = true\ncontext = 64000\nquality = 60\n\
             [[model]]\nid = \"mistral-large-4\"\nclass = \"reasoning\"\ntools = true\ncontext = 1048576\nquality = 88\n",
        )
        .unwrap();
        let run = |tier| models(&select(&pool, &with_paid(), Want::for_tier(tier), Needs { tools: true, tokens: 10 }).0)
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(run("brain"), ["deepseek/deepseek-r1:free", "mistral-large-4"]);
        assert_eq!(run("heavy"), ["mistral-large-4", "deepseek/deepseek-r1:free"]);
    }

    /// No model of the asked class: the request degrades to the next class.
    #[test]
    fn missing_class_falls_back_instead_of_failing() {
        let mut c = creds();
        c.remove("OPENROUTER_API_KEY");
        let brain = chain("brain", &c, true);
        assert_eq!(brain[0].model, "gemini-3.5-flash", "no reasoning model configured: standard serves");
        assert_eq!(brain.last().unwrap().model, "gemma-4-26b-a4b-it", "lite comes last");
    }

    #[test]
    fn cost_is_inferred_safely_and_declared_cost_wins() {
        let e = |id: &str| entry(id, true, 1, 1);
        assert_eq!(e("gemini-free").cost(), Cost::Free);
        assert_eq!(e("qwen/qwen3-coder:free").cost(), Cost::Free);
        assert_eq!(e("mistral-small-latest").cost(), Cost::Paid, "unknown ids are billable until declared free");
        let pool = parse_pool("[[model]]\nid = \"mistral-small-latest\"\ncost = \"free\"\nclass = \"lite\"\ntools = true\ncontext = 1\nquality = 1\n").unwrap();
        assert_eq!((pool[0].cost(), pool[0].class), (Cost::Free, Class::Lite));
    }

    #[test]
    fn explicit_ids_resolve_through_the_model_router() {
        let pool = parse_pool("[[model]]\nid = \"qwen/qwen3-coder:free\"\ntools = true\ncontext = 262000\nquality = 70\n").unwrap();
        let (chain, _) = select(&pool, &creds(), Want::for_tier("normal"), Needs { tools: true, tokens: 10 });
        assert!(chain[0].url.contains("openrouter.ai"));
        assert_eq!(chain[0].model, "qwen/qwen3-coder:free");
        let mistral = resolve_pool_id("magistral-medium-latest", &with_paid()).unwrap();
        assert!(mistral.url.contains("api.mistral.ai"), "{}", mistral.url);
    }

    #[test]
    fn hand_written_entries_win_over_discovered_ones() {
        let base = vec![entry("gemini-free", true, 1_000_000, 75)];
        let found = vec![entry("gemini-free", false, 1, 1), entry("nvidia/nemotron-3.5-lightning:free", true, 1_000_000, DISCOVERED_QUALITY)];
        let merged = merge_discovered(base, found);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], entry("gemini-free", true, 1_000_000, 75));
        let (chain, _) = select(&merged, &creds(), Want::for_tier("normal"), Needs { tools: true, tokens: 10 });
        assert_eq!(models(&chain), ["gemini-3.5-flash", "nvidia/nemotron-3.5-lightning:free"]);
    }

    #[test]
    fn free_slugs_always_go_to_openrouter() {
        let mut c = creds();
        c.insert("GEMINI_API_KEY_PAID".into(), "paid".into());
        for slug in ["google/gemma-4-26b-a4b-it:free", "openai/gpt-oss-20b:free"] {
            let b = resolve_pool_id(slug, &c).unwrap();
            assert!(b.url.contains("openrouter.ai"), "{slug} -> {}", b.url);
            assert_eq!(b.model, slug);
        }
    }

    #[test]
    fn invalid_files_are_rejected() {
        assert!(parse_pool("").is_err());
        assert!(parse_pool("[[model]]\nid = \"x\"\ntools = true\ncontext = 1\nquality = 101\n").is_err());
        assert!(parse_pool("[[model]]\nid = \"x\"\ntools = true\ncontext = 1\nquality = 5\nspeed = 3\n").is_err());
        assert!(parse_pool("[[model]]\nid = \"x\"\nclass = \"ultra\"\ntools = true\ncontext = 1\nquality = 5\n").is_err());
    }

    #[test]
    fn needs_reads_tools_and_size_from_the_payload() {
        let n = Needs::of(&json!({ "messages": [{ "role": "user", "content": "hi" }], "tools": [{ "type": "function" }] }));
        assert!(n.tools && n.tokens > 0);
        assert!(!Needs::of(&json!({ "messages": [], "tools": [] })).tools);
    }

    #[test]
    fn model_policy_blacklist_and_whitelist_filter_selection() {
        let entries = vec![
            entry("gemini-free", true, 1_000_000, 75),
            entry("thinkingmachines/inkling:free", true, 1_000_000, 40),
            entry("nvidia/nemotron-3.5-super-vl:free", true, 1_000_000, 40),
        ];
        let mut policy = ModelPolicy::default();
        policy.blacklist.insert("thinkingmachines/*".into());
        let (chain, skipped) = select_with_policy(&entries, &creds(), Want::for_tier("normal"), Needs { tools: true, tokens: 500 }, &policy);
        assert_eq!(models(&chain), ["gemini-3.5-flash", "nvidia/nemotron-3.5-super-vl:free"]);
        assert!(skipped.contains(&"thinkingmachines/inkling:free (blacklisted)".to_string()));

        policy.whitelist.insert("nvidia/*".into());
        let (chain2, skipped2) = select_with_policy(&entries, &creds(), Want::for_tier("normal"), Needs { tools: true, tokens: 500 }, &policy);
        assert_eq!(models(&chain2), ["nvidia/nemotron-3.5-super-vl:free"]);
        assert!(skipped2.contains(&"gemini-free (not whitelisted)".to_string()));
        assert!(skipped2.contains(&"thinkingmachines/inkling:free (blacklisted)".to_string()));
    }
}
