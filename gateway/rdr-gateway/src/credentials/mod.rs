//! Provider credential health, extracted from the former `rdr-proxy` binary.
//!
//! Two concerns live here because they share the credential tag:
//!
//! * account-level state (`no_credits`) persisted across restarts, keyed by a
//!   non-reversible tag so two keys for the same backend fail independently;
//! * cooldown bookkeeping in [`cooldown`], including the classify-then-cool
//!   path that every proxy failover loop calls.
//!
//! The raw bearer token never appears in keys, logs, or the state file.

pub mod budget;
pub mod cooldown;
pub mod disabled;
#[cfg(test)]
mod tests;

pub use cooldown::{
    classify_backend_error, extract_retry_after, handle_backend_error, handle_transport_failure,
    is_context_overflow, merge_cooldown, relayed_upstream, CooldownClass, CredentialTracking, Failover,
};
pub use budget::Budgets;
pub use disabled::{DisabledKeyView, DisabledKeys};

use crate::providers::BackendTarget;
use axum::http::HeaderMap;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Instant, SystemTime},
};
use tracing::warn;

/// Raw credential of a backend: the bearer token, or Anthropic's `x-api-key`.
/// Used for disabled-key bookkeeping; never log it, use [`credential_tag`].
pub fn credential_key(headers: &HeaderMap) -> Option<&str> {
    let token = if let Some(raw) = headers.get("Authorization").and_then(|v| v.to_str().ok()) {
        let raw = raw.trim();
        raw.strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
            .unwrap_or(raw)
            .trim()
    } else {
        headers.get("x-api-key").and_then(|v| v.to_str().ok())?.trim()
    };
    (!token.is_empty()).then_some(token)
}

/// The raw bearer token must never appear in cooldown keys or logs; two backends
/// sharing url+model but using different Google keys must fail independently.
pub fn credential_tag(headers: &HeaderMap) -> String {
    match credential_key(headers) {
        Some(token) => token_tag(token),
        None => "anon".to_string(),
    }
}

/// [`credential_tag`] of a raw token, e.g. one read from the vault.
pub fn token_tag(token: &str) -> String {
    // FNV-1a (64-bit), truncated to 32 bits for a compact stable tag.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in token.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", hash as u32)
}

pub fn backend_cooldown_key(b: &BackendTarget) -> String {
    format!("{}:{}:{}", b.url, b.model, credential_tag(&b.headers))
}

/// Account-level provider state, persisted across restarts and keyed by
/// `credential_tag`. Currently only `reason == "no_credits"` is recorded.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AccountState {
    pub reason: String,
    pub detail: String,
    pub model: String,
    pub since_unix: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Location of the persisted account-state file, derived from `$HOME`.
fn account_state_path() -> Option<std::path::PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .map(|home| {
            std::path::PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("laya")
                .join("account_state.json")
        })
}


pub fn strip_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let bearer = rest
            .find("Bearer ")
            .or_else(|| rest.find("bearer "));
        let aiza = rest.find("AIza");
        let (idx, is_bearer) = match (bearer, aiza) {
            (Some(b), Some(a)) => (b.min(a), b <= a),
            (Some(b), None) => (b, true),
            (None, Some(a)) => (a, false),
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        out.push_str(&rest[..idx]);
        let tail = &rest[idx..];
        if is_bearer {
            let prefix_len = 7;
            let token_len = tail[prefix_len..]
                .find(|c: char| c.is_whitespace())
                .unwrap_or(tail.len() - prefix_len);
            out.push_str("Bearer [redacted]");
            rest = &tail[prefix_len + token_len..];
        } else {
            let token_len = tail[4..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(tail.len() - 4);
            out.push_str("[redacted]");
            rest = &tail[4 + token_len..];
        }
    }
    out
}

pub fn truncate_detail(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Extracts `error.message` from an upstream JSON error body, falling back to
/// the trimmed raw body. The result is sanitized and truncated to 200 chars.
pub fn extract_error_detail(text: &str) -> String {
    let raw = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .map(|m| m.to_string())
        })
        .unwrap_or_else(|| text.trim().to_string());
    truncate_detail(&strip_secrets(raw.trim()), 200)
}

/// Inserts a `no_credits` entry for the backend's credential. Returns the tag
/// on the first insert only; an existing entry keeps its earliest
/// `since_unix` and is never overwritten.
pub fn record_account_state(
    states: &Mutex<HashMap<String, AccountState>>,
    b: &BackendTarget,
    detail: &str,
    now_unix: u64,
) -> Option<String> {
    let tag = credential_tag(&b.headers);
    let mut map = states.lock().unwrap();
    if map.contains_key(&tag) {
        return None;
    }
    map.insert(
        tag.clone(),
        AccountState {
            reason: "no_credits".into(),
            detail: truncate_detail(detail.trim(), 200),
            model: b.model.clone(),
            since_unix: now_unix,
        },
    );
    Some(tag)
}

/// True when this backend's credential is marked account-exhausted. Scoped by
/// credential, so the same url+model with a different key is unaffected.
pub fn credential_is_exhausted(
    states: &HashMap<String, AccountState>,
    b: &BackendTarget,
) -> bool {
    // An OpenRouter key out of credit still serves its zero-cost models.
    let zero_cost = b.url.contains("openrouter.ai") && !crate::providers::openrouter::is_paid(b);
    !zero_cost && states.contains_key(&credential_tag(&b.headers))
}

/// Clears account state for one tag, or for every tag when `tag` is None.
/// Returns the number of entries removed.
pub fn reset_account_state(
    states: &mut HashMap<String, AccountState>,
    tag: Option<&str>,
) -> usize {
    match tag {
        None => {
            let cleared = states.len();
            states.clear();
            cleared
        }
        Some(tag) => usize::from(states.remove(tag).is_some()),
    }
}

/// Drops entries for credentials no longer configured, e.g. a key rotated in
/// the vault: its tag never matches a backend again, so the entry would only
/// clutter `/health` forever. Returns the removed tags, sorted.
pub fn prune_account_states<'a>(
    states: &mut HashMap<String, AccountState>,
    live_tokens: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let live: std::collections::HashSet<String> =
        live_tokens.into_iter().map(|t| token_tag(t.trim())).collect();
    let mut removed: Vec<String> = states.keys().filter(|tag| !live.contains(*tag)).cloned().collect();
    removed.sort();
    for tag in &removed {
        states.remove(tag);
    }
    removed
}

/// Drops cooldown entries belonging to a single credential tag.
pub fn drop_cooldowns_for_tag(
    cooldowns: &mut HashMap<String, Instant>,
    tag: &str,
) {
    let suffix = format!(":{}", tag);
    cooldowns.retain(|key, _| !key.ends_with(&suffix));
}

pub fn load_account_states_from(
    path: &std::path::Path,
) -> HashMap<String, AccountState> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return HashMap::new();
        }
        Err(err) => {
            warn!(
                "[account-state] Could not read {}: {} - starting empty",
                path.display(),
                err
            );
            return HashMap::new();
        }
    };
    match serde_json::from_str::<HashMap<String, AccountState>>(&text) {
        Ok(states) => states,
        Err(err) => {
            warn!(
                "[account-state] Corrupt {}: {} - starting empty",
                path.display(),
                err
            );
            HashMap::new()
        }
    }
}

pub fn load_account_states() -> HashMap<String, AccountState> {
    match account_state_path() {
        Some(path) => load_account_states_from(&path),
        None => HashMap::new(),
    }
}

/// Writes atomically: temp file in the same directory, then rename.
pub fn persist_account_states_to(
    path: &std::path::Path,
    states: &HashMap<String, AccountState>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(states).unwrap_or_else(|_| "{}".into());
    let unique = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_file_name(format!(
        ".account_state.{}.{}.tmp",
        std::process::id(),
        unique
    ));
    std::fs::write(&tmp, body)?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Persists a snapshot taken under the lock; never called while holding it.
pub fn persist_account_states(states: &HashMap<String, AccountState>) {
    let Some(path) = account_state_path() else {
        return;
    };
    if let Err(err) = persist_account_states_to(&path, states) {
        warn!(
            "[account-state] Failed to persist {}: {}",
            path.display(),
            err
        );
    }
}
