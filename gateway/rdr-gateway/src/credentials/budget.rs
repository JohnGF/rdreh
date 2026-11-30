//! Pre-flight quota budgeting for backends with published limits.
//!
//! LiteLLM tracks TPM/RPM per deployment and filters before the call; laya did
//! that only for Groq's hardcoded 28k-char ceiling, so free tiers were found
//! out by their 429s. Rules come from `providers.toml` `limits`; usage is a
//! rolling window per [`backend_cooldown_key`], kept in memory (a restart
//! forgets it, which errs towards trying the backend).

use super::{backend_cooldown_key, credential_tag, token_tag};
use crate::{
    config::ProvidersConfig,
    providers::{section_for, BackendTarget},
};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone)]
struct Rule {
    /// The `providers.toml` section it was declared in; it only governs that
    /// provider's backends.
    section: String,
    /// Model id, or a pattern with `*` wildcards.
    model: String,
    /// Shared usage window name; `None` counts each backend separately.
    pool: Option<String>,
    /// Credential tag the rule is scoped to; `None` matches any key.
    tag: Option<String>,
    tpm: Option<u64>,
    rpm: Option<u32>,
    rpd: Option<u32>,
}

#[derive(Default)]
struct Usage {
    /// (sent at, estimated input tokens) within the last minute.
    minute: VecDeque<(Instant, u64)>,
    /// Send times within the last 24h; only kept when a rule sets `rpd`.
    day: VecDeque<Instant>,
}

impl Usage {
    fn prune(&mut self, now: Instant) {
        while self.minute.front().is_some_and(|(t, _)| now.duration_since(*t) >= MINUTE) {
            self.minute.pop_front();
        }
        while self.day.front().is_some_and(|t| now.duration_since(*t) >= DAY) {
            self.day.pop_front();
        }
    }
}

#[derive(Default)]
pub struct Budgets {
    rules: Vec<Rule>,
    usage: Mutex<HashMap<String, Usage>>,
}

/// Rough input-token estimate: serialized request bytes / 4. Counts tool
/// schemas and structured content, which providers bill as input too.
pub fn estimate_tokens(payload: &Value) -> u64 {
    serde_json::to_vec(payload).map_or(0, |v| v.len() as u64 / 4)
}

impl Budgets {
    /// Resolves each rule's `key` to a credential tag. A rule naming a key
    /// that is not configured can never match, so it is dropped.
    pub fn new(cfg: &ProvidersConfig, creds: &HashMap<String, String>) -> Self {
        let rules = cfg
            .0
            .iter()
            .flat_map(|(section, config)| config.limits.iter().map(move |r| (section, r)))
            .filter_map(|(section, r)| {
                let tag = match &r.key {
                    Some(k) => Some(token_tag(creds.get(k)?)),
                    None => None,
                };
                Some(Rule { section: section.clone(), model: r.model.clone(), pool: r.pool.clone(), tag, tpm: r.tpm, rpm: r.rpm, rpd: r.rpd })
            })
            .collect();
        Self { rules, usage: Mutex::new(HashMap::new()) }
    }

    /// The rule governing `b`: an exact model match wins over a pattern.
    fn rule(&self, b: &BackendTarget) -> Option<&Rule> {
        let tag = credential_tag(&b.headers);
        let section = section_for(b)?;
        let keyed = |r: &&Rule| r.section == section && r.tag.as_ref().is_none_or(|t| *t == tag);
        self.rules
            .iter()
            .filter(keyed)
            .find(|r| r.model == b.model)
            .or_else(|| self.rules.iter().filter(keyed).find(|r| glob_match(&r.model, &b.model)))
    }

    /// Key of the shared limit `b` belongs to on its credential, when its rule
    /// names a `pool`. Usage windows and cooldowns are both counted under it,
    /// so a 429 from one member keeps the whole pool off. Ends in `:<tag>`,
    /// so a credential reset clears it with the backend's own cooldowns.
    pub fn pool_key(&self, b: &BackendTarget) -> Option<String> {
        self.rule(b).and_then(|rule| Self::rule_pool_key(rule, b))
    }

    fn rule_pool_key(rule: &Rule, b: &BackendTarget) -> Option<String> {
        let pool = rule.pool.as_ref()?;
        Some(format!("pool:{}:{}", pool, credential_tag(&b.headers)))
    }

    /// Where `b`'s usage is counted: its own window, or its rule's shared pool
    /// for this credential.
    fn usage_key(rule: &Rule, b: &BackendTarget) -> String {
        Self::rule_pool_key(rule, b).unwrap_or_else(|| backend_cooldown_key(b))
    }

    /// `Err(reason)` when sending `tokens` more to `b` would exceed a limit.
    pub fn check(&self, b: &BackendTarget, tokens: u64) -> Result<(), String> {
        let Some(rule) = self.rule(b) else { return Ok(()) };
        let now = Instant::now();
        let mut usage = self.usage.lock().unwrap();
        let Some(u) = usage.get_mut(&Self::usage_key(rule, b)) else {
            return match rule.tpm {
                Some(tpm) if tokens > tpm => Err(format!("request ~{tokens} tokens > {tpm} TPM")),
                _ => Ok(()),
            };
        };
        u.prune(now);
        if let Some(tpm) = rule.tpm {
            let used: u64 = u.minute.iter().map(|(_, t)| t).sum();
            if used + tokens > tpm {
                return Err(format!("~{used}+{tokens} tokens > {tpm} TPM"));
            }
        }
        if let Some(rpm) = rule.rpm.filter(|&rpm| u.minute.len() as u32 >= rpm) {
            return Err(format!("{} requests >= {rpm} RPM", u.minute.len()));
        }
        if let Some(rpd) = rule.rpd.filter(|&rpd| u.day.len() as u32 >= rpd) {
            return Err(format!("{} requests >= {rpd} RPD", u.day.len()));
        }
        Ok(())
    }

    /// How long until [`Budgets::check`] would pass for `tokens` more to `b`,
    /// as the rolling windows age out. `None` when no wait helps: the request
    /// alone exceeds the TPM limit.
    pub fn retry_after(&self, b: &BackendTarget, tokens: u64) -> Option<Duration> {
        let Some(rule) = self.rule(b) else { return Some(Duration::ZERO) };
        if rule.tpm.is_some_and(|tpm| tokens > tpm) {
            return None;
        }
        let now = Instant::now();
        let mut usage = self.usage.lock().unwrap();
        let Some(u) = usage.get_mut(&Self::usage_key(rule, b)) else { return Some(Duration::ZERO) };
        u.prune(now);
        let expires = |sent: Instant, window: Duration| window.saturating_sub(now.duration_since(sent));
        let mut wait = Duration::ZERO;
        if let Some(tpm) = rule.tpm {
            let mut used: u64 = u.minute.iter().map(|(_, t)| t).sum();
            for &(sent, t) in &u.minute {
                if used + tokens <= tpm {
                    break;
                }
                used -= t;
                wait = wait.max(expires(sent, MINUTE));
            }
        }
        // The oldest `len + 1 - limit` sends must age out for one more to fit.
        if let Some(i) = rule.rpm.and_then(|rpm| (u.minute.len() + 1).checked_sub(rpm as usize + 1)) {
            wait = wait.max(expires(u.minute[i].0, MINUTE));
        }
        if let Some(i) = rule.rpd.and_then(|rpd| (u.day.len() + 1).checked_sub(rpd as usize + 1)) {
            wait = wait.max(expires(u.day[i], DAY));
        }
        Some(wait)
    }

    /// Call when a request is actually sent to `b`.
    pub fn record(&self, b: &BackendTarget, tokens: u64) {
        let Some(rule) = self.rule(b) else { return };
        let now = Instant::now();
        let mut usage = self.usage.lock().unwrap();
        let u = usage.entry(Self::usage_key(rule, b)).or_default();
        u.prune(now);
        u.minute.push_back((now, tokens));
        if rule.rpd.is_some() {
            u.day.push_back(now);
        }
    }
}

/// `*` matches any run of characters; everything else must match exactly.
fn glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || !text[first.len()..].ends_with(last) || text.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    fn backend(model: &str, key: &str) -> BackendTarget {
        let mut headers = HeaderMap::new();
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {key}")).unwrap());
        BackendTarget {
            name: model.into(),
            provider: "test".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: model.into(),
            headers,
        }
    }

    fn budgets(toml: &str) -> Budgets {
        let creds = HashMap::from([
            ("GEMINI_API_KEY".to_string(), "free-key".to_string()),
            ("GEMINI_API_KEY_PAID".to_string(), "paid-key".to_string()),
        ]);
        Budgets::new(&ProvidersConfig::parse(toml).unwrap(), &creds)
    }

    #[test]
    fn glob_patterns() {
        assert!(glob_match("*:free", "nvidia/nemotron-3.5-super-vl:free"));
        assert!(!glob_match("*:free", "openai/gpt-x"));
        assert!(glob_match("openrouter/free", "openrouter/free"));
        assert!(glob_match("a*b*c", "a-x-b-y-c"));
        assert!(!glob_match("ab*ba", "aba"), "prefix and suffix may not overlap");
    }

    /// OpenRouter's free-model limit (20 RPM per key) spans every `:free` model.
    #[test]
    fn pooled_rules_share_one_window_across_models() {
        let b = budgets(
            "[[gemini.limits]]\nmodel = \"*:free\"\npool = \"or-free\"\nrpm = 2\n\n\
             [[gemini.limits]]\nmodel = \"openrouter/free\"\npool = \"or-free\"\nrpm = 2\n",
        );
        let (a, c, router) = (backend("x/a:free", "free-key"), backend("y/c:free", "free-key"), backend("openrouter/free", "free-key"));
        b.record(&a, 1);
        b.record(&router, 1);
        assert!(b.check(&c, 1).unwrap_err().contains("RPM"), "a third free model shares the exhausted pool");
        assert!(b.retry_after(&c, 1).unwrap() > Duration::from_secs(58));
        assert!(b.check(&backend("x/a:free", "paid-key"), 1).is_ok(), "pools are per credential");
        assert!(b.check(&backend("x/paid", "free-key"), 1).is_ok(), "non-matching models are free of it");
    }

    /// A catch-all under one provider used to govern every provider's models,
    /// applying the wrong RPM and shadowing their own pattern rules.
    #[test]
    fn rules_only_govern_their_own_provider() {
        let creds = HashMap::from([("K".to_string(), "k".to_string())]);
        let cfg = ProvidersConfig::parse(
            "[[deepseek.limits]]\nmodel = \"*\"\nrpm = 1\n\n\
             [[groq.limits]]\nmodel = \"same\"\nrpm = 1\n\n\
             [[openrouter.limits]]\nmodel = \"*:free\"\npool = \"or-free\"\nrpm = 5\n",
        )
        .unwrap();
        let b = Budgets::new(&cfg, &creds);
        let at = |host: &str, model: &str| BackendTarget { url: format!("https://{host}/v1/chat/completions"), ..backend(model, "k") };

        let deepseek = at("api.deepseek.com", "deepseek-chat");
        b.record(&deepseek, 1);
        assert!(b.check(&deepseek, 1).is_err(), "the catch-all governs its own provider");
        let mistral = at("api.mistral.ai", "mistral-small-latest");
        b.record(&mistral, 1);
        assert!(b.check(&mistral, 1).is_ok(), "and no other provider");

        assert!(b.pool_key(&at("openrouter.ai", "x/a:free")).is_some(), "the pool rule is not shadowed");
        assert!(b.pool_key(&at("api.deepseek.com", "x/a:free")).is_none());

        let groq = at("api.groq.com", "same");
        b.record(&groq, 1);
        assert!(b.check(&groq, 1).is_err());
        assert!(b.check(&at("api.openai.com", "same"), 1).is_ok(), "exact names are scoped too");
    }

    #[test]
    fn exact_rule_wins_over_pattern() {
        let b = budgets("[[gemini.limits]]\nmodel = \"*\"\nrpm = 1\n\n[[gemini.limits]]\nmodel = \"lite\"\nrpm = 5\n");
        let lite = backend("lite", "free-key");
        b.record(&lite, 1);
        assert!(b.check(&lite, 1).is_ok(), "lite's own rpm=5 applies, not the catch-all");
    }

    #[test]
    fn tpm_window_blocks_until_room() {
        let b = budgets("[[gemini.limits]]\nmodel = \"lite\"\ntpm = 1000\n");
        let lite = backend("lite", "free-key");
        assert!(b.check(&lite, 600).is_ok());
        b.record(&lite, 600);
        assert!(b.check(&lite, 300).is_ok());
        assert!(b.check(&lite, 500).is_err());
        assert!(b.check(&lite, 2000).is_err(), "a single oversized request never fits");
    }

    #[test]
    fn retry_after_waits_for_the_window() {
        let b = budgets("[[gemini.limits]]\nmodel = \"lite\"\ntpm = 1000\nrpm = 1\n\n[[gemini.limits]]\nmodel = \"flash\"\nrpd = 1\n");
        let lite = backend("lite", "free-key");
        assert_eq!(b.retry_after(&lite, 500), Some(Duration::ZERO));
        assert_eq!(b.retry_after(&lite, 2000), None, "a single oversized request never fits");
        b.record(&lite, 600);
        let wait = b.retry_after(&lite, 300).unwrap();
        assert!(wait > Duration::from_secs(58) && wait <= MINUTE, "RPM wait {wait:?}");
        let flash = backend("flash", "free-key");
        b.record(&flash, 1);
        assert!(b.retry_after(&flash, 1).unwrap() > Duration::from_secs(23 * 3600), "RPD waits a day");
        assert_eq!(b.retry_after(&backend("other", "free-key"), u64::MAX), Some(Duration::ZERO));
    }

    #[test]
    fn tpm_retry_after_counts_only_what_must_expire() {
        let b = budgets("[[gemini.limits]]\nmodel = \"lite\"\ntpm = 1000\n");
        let lite = backend("lite", "free-key");
        b.record(&lite, 600);
        assert_eq!(b.retry_after(&lite, 300), Some(Duration::ZERO));
        assert!(b.retry_after(&lite, 500).unwrap() > Duration::from_secs(58));
    }

    #[test]
    fn rpm_and_rpd_count_requests() {
        let b = budgets("[[gemini.limits]]\nmodel = \"lite\"\nrpm = 2\n\n[[gemini.limits]]\nmodel = \"flash\"\nrpd = 1\n");
        let lite = backend("lite", "free-key");
        b.record(&lite, 1);
        b.record(&lite, 1);
        assert!(b.check(&lite, 1).unwrap_err().contains("RPM"));
        let flash = backend("flash", "free-key");
        b.record(&flash, 1);
        assert!(b.check(&flash, 1).unwrap_err().contains("RPD"));
    }

    #[test]
    fn key_scope_only_matches_that_credential() {
        let b = budgets("[[gemini.limits]]\nmodel = \"flash\"\nkey = \"GEMINI_API_KEY\"\nrpm = 1\n");
        let free = backend("flash", "free-key");
        let paid = backend("flash", "paid-key");
        b.record(&free, 1);
        b.record(&paid, 1);
        assert!(b.check(&free, 1).is_err());
        assert!(b.check(&paid, 1).is_ok());
        assert!(b.check(&backend("other", "free-key"), u64::MAX).is_ok());
    }

    #[test]
    fn rule_with_unconfigured_key_is_dropped() {
        let creds = HashMap::new();
        let cfg = ProvidersConfig::parse("[[gemini.limits]]\nmodel = \"flash\"\nkey = \"GEMINI_API_KEY\"\nrpm = 0\n").unwrap();
        let b = Budgets::new(&cfg, &creds);
        assert!(b.check(&backend("flash", "free-key"), 1).is_ok());
    }
}
