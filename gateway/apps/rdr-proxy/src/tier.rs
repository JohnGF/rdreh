//! Picks the routing tier when the router is free to choose (`auto`, or a
//! model name it does not know).
//!
//! A conversation whose cache is warm reuses the tier of its last routed turn
//! without classifying: cache affinity keeps it on the warm backend anyway, and
//! an idle GPU takes ~250 ms to wake for the classifier.
//!
//! `LAYA_TIER_MODE` chooses who decides the rest:
//! * `rules` (default): the rules alone; the classifier never runs.
//! * `shadow`: the classifier routes; the keyword rules run beside it
//!   and every turn logs `tier shadow: model=… rules=… agree|DISAGREE`.
//! * `model`: the classifier alone.
//!
//! In shadow mode every turn is appended, with both picks and the head of the
//! prompt, to `LAYA_TIER_SHADOW_LOG` (default
//! `~/.local/state/laya/tier_shadow.jsonl`, capped at 20 MB) so the rules can
//! be tuned against it with `rdr-classify --replay`; the journal never gets
//! prompt text. The rules come from `LAYA_RULES_FILE` (see `routing::rules`).

use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::routing::rules::rule_tier;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TierMode {
    Shadow,
    Model,
    Rules,
}

pub(crate) fn mode() -> TierMode {
    static MODE: std::sync::OnceLock<TierMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("LAYA_TIER_MODE").unwrap_or_default().to_ascii_lowercase().as_str() {
        "model" => TierMode::Model,
        "shadow" => TierMode::Shadow,
        "" | "rules" => TierMode::Rules,
        other => {
            warn!("unknown LAYA_TIER_MODE '{}'; using rules", other);
            TierMode::Rules
        }
    })
}

pub(crate) async fn pick(state: &AppState, trace_id: &str, client_payload: &Value, prompt: &str, total_chars: usize) -> String {
    let warm = state
        .cache_sessions
        .affinity(client_payload, std::time::Instant::now(), &state.cache_watch)
        .filter(|a| !crate::cache_affinity::outgrew_groq(a, total_chars));
    if let Some((aff, tier)) = warm.and_then(|a| a.tier.clone().map(|t| (a, t))) {
        info!(
            "[{}] tier: '{}' reused, {} is warm on {}; classifier skipped",
            trace_id, tier, aff.label, aff.backend.model
        );
        return tier;
    }

    let mode = mode();
    let rules = (mode != TierMode::Model).then(|| rule_tier(prompt));
    if let (TierMode::Rules, Some(r)) = (mode, rules) {
        info!("[{}] tier: '{}' from rules ({}) len={}", trace_id, r.tier, r.why, prompt.len());
        return r.tier.to_string();
    }

    let model = evaluate_tier(&state.embedded_model, &state.client, &state.rdr_url, prompt).await;
    if let Some(r) = rules {
        info!(
            "[{}] tier shadow: model={} rules={} ({}) {} len={}",
            trace_id,
            model,
            r.tier,
            r.why,
            if model == r.tier { "agree" } else { "DISAGREE" },
            prompt.len()
        );
        record_turn(trace_id, &model, r, prompt);
    }
    model
}

const SHADOW_LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// Enough of the prompt for the rules' words; the full length is logged beside it.
const SHADOW_LOG_PROMPT_CHARS: usize = 1000;

fn shadow_log_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("LAYA_TIER_SHADOW_LOG") {
        return (!p.is_empty()).then(|| p.into());
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state")))?;
    Some(state.join("laya/tier_shadow.jsonl"))
}

fn record_turn(trace_id: &str, model: &str, rules: rdr_gateway::routing::rules::RuleTier, prompt: &str) {
    use std::io::Write;
    let Some(path) = shadow_log_path() else { return };
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > SHADOW_LOG_MAX_BYTES) {
        debug!("[{}] tier shadow: {} is full; turn not recorded", trace_id, path.display());
        return;
    }
    let line = json!({
        "ts": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "trace_id": trace_id,
        "model": model,
        "rules": rules.tier,
        "why": rules.why,
        "agree": model == rules.tier,
        "len": prompt.len(),
        // Scrubbed: this is the raw client prompt (taken before outbound DLP) and it
        // persists on disk. Always applies every pattern, whatever LAYA_REDACT says.
        "prompt": rdr_gateway::scrub_secrets(&prompt.chars().take(SHADOW_LOG_PROMPT_CHARS).collect::<String>()).0,
    });
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path)
        })
        .and_then(|mut f| writeln!(f, "{line}"));
    if let Err(e) = written {
        warn!("[{}] tier shadow: cannot write {}: {}", trace_id, path.display(), e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdr_gateway::cache::sessions::TurnOutcome;
    use rdr_gateway::cache::CachedUsage;

    fn convo(turns: usize) -> Value {
        let mut messages = vec![json!({ "role": "user", "content": "plan the router rewrite" })];
        for i in 0..turns {
            messages.push(json!({ "role": "assistant", "content": format!("step {i}") }));
            messages.push(json!({ "role": "user", "content": format!("more {i}") }));
        }
        json!({ "model": "auto", "messages": messages })
    }

    #[tokio::test]
    async fn warm_conversations_reuse_their_tier_without_classifying() {
        let state = AppState::new(std::sync::Arc::new(std::collections::HashMap::new()), None);
        let ds = BackendTarget {
            name: "ds".into(),
            provider: "DeepSeek Direct".into(),
            url: "https://ds.example/v1".into(),
            model: "deepseek-chat".into(),
            headers: HeaderMap::new(),
        };
        state.cache_sessions.begin_turn("t0", &convo(0), "pi", std::time::Instant::now());
        state.cache_sessions.note_tier("t0", "brain");
        let u = CachedUsage { prompt_tokens: 30_000, cached_tokens: 0, cache_write_tokens: 0, completion_tokens: 10 };
        state.cache_sessions.finish_turn("t0", TurnOutcome { backend: &ds, usage: Some(&u), replay_body: None }, &state.cache_watch);

        // No classifier is loaded; without the skip this would fall back to "normal".
        assert_eq!(pick(&state, "t1", &convo(1), "more 0", 1_000).await, "brain");
    }
}
