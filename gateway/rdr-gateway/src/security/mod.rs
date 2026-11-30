use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static SECRET_PATTERNS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "PRIVATE_KEY",
            Regex::new(r"-----BEGIN (?:[A-Z0-9_-]+ )?PRIVATE KEY-----[\s\S]*?-----END (?:[A-Z0-9_-]+ )?PRIVATE KEY-----").unwrap(),
        ),
        (
            "OPENAI_KEY",
            Regex::new(r"\bsk-(?:proj-)?[A-Za-z0-9_-]{20,}\b").unwrap(),
        ),
        (
            "GEMINI_KEY",
            Regex::new(r"\bAIza[0-9A-Za-z\-_]{32,40}\b").unwrap(),
        ),
        (
            "GITHUB_PAT",
            Regex::new(r"\bgh[pousr]_[A-Za-z0-9_]{36,}\b").unwrap(),
        ),
        (
            "AWS_KEY_ID",
            Regex::new(r"\b(?:AKIA|AGPA|AIDA|AROA|AIPA|ANPA|ANVA|ASIA)[A-Z0-9]{16}\b").unwrap(),
        ),
        (
            "JWT_TOKEN",
            Regex::new(r"\beyJ[A-Za-z0-9-_=]{10,}\.eyJ[A-Za-z0-9-_=]{10,}\.[A-Za-z0-9-_.+/=]{10,}\b").unwrap(),
        ),
    ]
});

/// Which secret patterns are redacted from outbound payloads.
///
/// Configured once from the environment:
/// - `LAYA_REDACT=off` (or `0`/`false`) disables outbound redaction entirely.
/// - `LAYA_REDACT_SKIP=JWT_TOKEN,GITHUB_PAT` disables only the named patterns,
///   e.g. to hand an agent an access token on purpose.
///
/// Log scrubbing ([`scrub_secrets`]) ignores this policy and always redacts.
#[derive(Debug, Clone, Default)]
pub struct RedactPolicy {
    pub enabled: bool,
    pub skip: Vec<String>,
}

impl RedactPolicy {
    pub fn all() -> Self {
        Self { enabled: true, skip: Vec::new() }
    }

    pub fn parse(redact: Option<&str>, skip: Option<&str>) -> Self {
        let enabled = !matches!(
            redact.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
            Some("off" | "0" | "false" | "no")
        );
        let skip = skip
            .unwrap_or("")
            .split(',')
            .map(|n| n.trim().to_ascii_uppercase())
            .filter(|n| !n.is_empty())
            .collect();
        Self { enabled, skip }
    }

    /// Process-wide policy read from `LAYA_REDACT` / `LAYA_REDACT_SKIP`.
    pub fn from_env() -> &'static Self {
        static POLICY: std::sync::OnceLock<RedactPolicy> = std::sync::OnceLock::new();
        POLICY.get_or_init(|| {
            let p = Self::parse(
                std::env::var("LAYA_REDACT").ok().as_deref(),
                std::env::var("LAYA_REDACT_SKIP").ok().as_deref(),
            );
            if !p.enabled {
                tracing::warn!("[DLP] Outbound secret redaction disabled (LAYA_REDACT=off)");
            } else if !p.skip.is_empty() {
                tracing::warn!("[DLP] Outbound redaction skips patterns: {}", p.skip.join(","));
            }
            p
        })
    }

    fn applies(&self, name: &str) -> bool {
        self.enabled && !self.skip.iter().any(|s| s == name)
    }
}

/// Runtime pause of outbound redaction (`rdr-redact off`).
///
/// 0 = not paused, `u64::MAX` = paused until resumed, otherwise the unix second
/// the pause ends. In memory only: a proxy restart always re-enables redaction.
static PAUSED_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Current pause state of outbound redaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactPause {
    Active,
    PausedFor { remaining_secs: u64 },
    PausedUntilResumed,
}

/// Pauses outbound redaction for `duration`, or until [`resume_redaction`] when `None`.
pub fn pause_redaction(duration: Option<std::time::Duration>) -> RedactPause {
    let until = duration.map_or(u64::MAX, |d| now_secs().saturating_add(d.as_secs().max(1)));
    PAUSED_UNTIL.store(until, std::sync::atomic::Ordering::SeqCst);
    tracing::warn!("[DLP] Outbound redaction PAUSED ({:?})", redaction_pause());
    redaction_pause()
}

/// Re-enables outbound redaction immediately.
pub fn resume_redaction() -> RedactPause {
    PAUSED_UNTIL.store(0, std::sync::atomic::Ordering::SeqCst);
    tracing::info!("[DLP] Outbound redaction resumed");
    RedactPause::Active
}

pub fn redaction_pause() -> RedactPause {
    match PAUSED_UNTIL.load(std::sync::atomic::Ordering::SeqCst) {
        0 => RedactPause::Active,
        u64::MAX => RedactPause::PausedUntilResumed,
        until => match until.checked_sub(now_secs()) {
            Some(r) if r > 0 => RedactPause::PausedFor { remaining_secs: r },
            _ => {
                // Expired: clear unless someone re-paused meanwhile.
                let _ = PAUSED_UNTIL.compare_exchange(
                    until, 0, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst,
                );
                RedactPause::Active
            }
        },
    }
}

impl RedactPolicy {
    /// Policy for the next outbound payload: the env policy, or nothing while paused.
    pub fn effective() -> RedactPolicy {
        match redaction_pause() {
            RedactPause::Active => Self::from_env().clone(),
            _ => RedactPolicy { enabled: false, skip: Vec::new() },
        }
    }
}

/// Redacts sensitive credentials from arbitrary text strings in-memory.
/// Returns the sanitized string and the count of secrets redacted.
/// Always applies every pattern; use [`scrub_secrets_with`] for policy-driven redaction.
pub fn scrub_secrets(text: &str) -> (String, usize) {
    scrub_secrets_with(text, &RedactPolicy::all())
}

/// Like [`scrub_secrets`], applying only the patterns `policy` allows.
pub fn scrub_secrets_with(text: &str, policy: &RedactPolicy) -> (String, usize) {
    let mut sanitized = text.to_string();
    let mut count = 0;
    if !policy.enabled {
        return (sanitized, 0);
    }

    for (name, re) in SECRET_PATTERNS.iter() {
        if !policy.applies(name) {
            continue;
        }
        let matches = re.find_iter(&sanitized).count();
        if matches > 0 {
            count += matches;
            sanitized = re
                .replace_all(&sanitized, format!("[REDACTED_{}_BY_LAYA]", name))
                .to_string();
        }
    }

    (sanitized, count)
}

/// Recursively traverses a JSON payload and sanitizes all string fields in-place.
/// Returns total number of secrets redacted across all nested strings.
pub fn scrub_json_value(val: &mut Value) -> usize {
    scrub_json_value_with(val, &RedactPolicy::all())
}

/// Like [`scrub_json_value`], applying only the patterns `policy` allows.
pub fn scrub_json_value_with(val: &mut Value, policy: &RedactPolicy) -> usize {
    if !policy.enabled {
        return 0;
    }
    let mut total_redactions = 0;

    match val {
        Value::String(s) => {
            let (cleaned, count) = scrub_secrets_with(s, policy);
            if count > 0 {
                *s = cleaned;
                total_redactions += count;
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                total_redactions += scrub_json_value_with(item, policy);
            }
        }
        Value::Object(map) => {
            for (_, item) in map.iter_mut() {
                total_redactions += scrub_json_value_with(item, policy);
            }
        }
        _ => {}
    }

    total_redactions
}

/// Opening tag of the note appended by [`append_redaction_notice`].
pub const REDACTION_NOTICE_TAG: &str = "<rdr-redaction>";

static PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[REDACTED_([A-Z0-9_]+?)_BY_LAYA\]").unwrap());

/// Pattern names whose placeholders appear anywhere in `val`, sorted and deduplicated.
pub fn redacted_pattern_names(val: &Value) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    collect_placeholders(val, &mut names);
    names.into_iter().collect()
}

fn collect_placeholders(val: &Value, out: &mut std::collections::BTreeSet<String>) {
    match val {
        Value::String(s) => {
            for c in PLACEHOLDER_RE.captures_iter(s) {
                out.insert(c[1].to_string());
            }
        }
        Value::Array(a) => a.iter().for_each(|v| collect_placeholders(v, out)),
        Value::Object(m) => m.values().for_each(|v| collect_placeholders(v, out)),
        _ => {}
    }
}

fn redaction_notice(names: &[String]) -> String {
    format!(
        "{REDACTION_NOTICE_TAG}\nLaya removed credential(s) ({}) from this conversation before it reached you. \
Every [REDACTED_*_BY_LAYA] marker is a placeholder, not a usable value: never pass one to a tool, \
command or API. If the task needs the credential, ask the user to export it as an environment \
variable (e.g. API_TOKEN) and reference it by name ($API_TOKEN) in commands.\n</rdr-redaction>",
        names.join(", ")
    )
}

/// Tells the model that placeholders in the payload are not real credentials.
///
/// Without this the model treats `[REDACTED_JWT_TOKEN_BY_LAYA]` as the token and
/// sends it to an API, which fails with an opaque 401. The note is appended to
/// the **last** message (user or tool turn) so the cached prefix is untouched and
/// providers that reject non-leading system messages still accept it. Skipped when
/// the last message is an assistant prefill or has no text content.
///
/// Returns the pattern names mentioned (empty when nothing was appended).
pub fn append_redaction_notice(body: &mut Value) -> Vec<String> {
    let names = redacted_pattern_names(body);
    if names.is_empty() {
        return names;
    }
    let Some(last) = body.get_mut("messages").and_then(|m| m.as_array_mut()).and_then(|m| m.last_mut()) else {
        return Vec::new();
    };
    if !matches!(last.get("role").and_then(|r| r.as_str()), Some("user" | "tool")) {
        return Vec::new();
    }
    let notice = redaction_notice(&names);
    match last.get_mut("content") {
        Some(Value::String(c)) if !c.contains(REDACTION_NOTICE_TAG) => {
            c.push_str("\n\n");
            c.push_str(&notice);
        }
        Some(Value::Array(parts)) => {
            let already = parts.iter().any(|p| {
                p.get("text").and_then(|t| t.as_str()).is_some_and(|t| t.contains(REDACTION_NOTICE_TAG))
            });
            if already {
                return Vec::new();
            }
            parts.push(serde_json::json!({"type": "text", "text": notice}));
        }
        _ => return Vec::new(),
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_scrub_secrets_text() {
        let input = "Check key sk-abcdef12345678901234567890 and AIzaSyD1234567890123456789012345678901";
        let (cleaned, count) = scrub_secrets(input);
        assert_eq!(count, 2);
        assert!(cleaned.contains("[REDACTED_OPENAI_KEY_BY_LAYA]"));
        assert!(cleaned.contains("[REDACTED_GEMINI_KEY_BY_LAYA]"));
    }

    #[test]
    fn test_scrub_private_key() {
        let input = "Server cert:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA0\n-----END RSA PRIVATE KEY-----\nDone.";
        let (cleaned, count) = scrub_secrets(input);
        assert_eq!(count, 1);
        assert!(cleaned.contains("[REDACTED_PRIVATE_KEY_BY_LAYA]"));
        assert!(!cleaned.contains("MIIEowIBAAKCAQEA0"));
    }

    #[test]
    fn test_scrub_json_payload() {
        let mut payload = json!({
            "model": "deepseek-chat",
            "messages": [
                {
                    "role": "user",
                    "content": "My AWS token is AKIA1234567890ABCDEF and github ghp_123456789012345678901234567890123456"
                }
            ]
        });

        let redacted = scrub_json_value(&mut payload);
        assert_eq!(redacted, 2);
        let content = payload["messages"][0]["content"].as_str().unwrap();
        assert!(content.contains("[REDACTED_AWS_KEY_ID_BY_LAYA]"));
        assert!(content.contains("[REDACTED_GITHUB_PAT_BY_LAYA]"));
    }

    #[test]
    fn test_policy_off_redacts_nothing() {
        let p = RedactPolicy::parse(Some("off"), None);
        let input = "key sk-abcdef12345678901234567890";
        assert_eq!(scrub_secrets_with(input, &p), (input.to_string(), 0));
    }

    #[test]
    fn test_policy_skip_keeps_named_pattern_only() {
        let p = RedactPolicy::parse(None, Some(" jwt_token "));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijklmnop";
        let input = format!("{jwt} and sk-abcdef12345678901234567890");
        let (cleaned, count) = scrub_secrets_with(&input, &p);
        assert_eq!(count, 1);
        assert!(cleaned.contains(jwt));
        assert!(cleaned.contains("[REDACTED_OPENAI_KEY_BY_LAYA]"));
    }

    #[test]
    fn test_pause_and_resume() {
        // Single test touches the global so parallel tests cannot race on it.
        assert_eq!(redaction_pause(), RedactPause::Active);
        assert!(matches!(
            pause_redaction(Some(std::time::Duration::from_secs(900))),
            RedactPause::PausedFor { remaining_secs } if remaining_secs > 890
        ));
        assert!(!RedactPolicy::effective().enabled);
        assert_eq!(pause_redaction(None), RedactPause::PausedUntilResumed);
        assert_eq!(resume_redaction(), RedactPause::Active);
        // An already-expired pause reads as active and clears itself.
        PAUSED_UNTIL.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(redaction_pause(), RedactPause::Active);
        assert_eq!(PAUSED_UNTIL.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn test_policy_default_is_on() {
        let p = RedactPolicy::parse(None, None);
        assert!(p.enabled && p.skip.is_empty());
    }

    #[test]
    fn test_notice_appended_to_last_user_message() {
        let mut body = json!({"messages": [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "token [REDACTED_JWT_TOKEN_BY_LAYA] and [REDACTED_GITHUB_PAT_BY_LAYA]"},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "call the api"}
        ]});
        let names = append_redaction_notice(&mut body);
        assert_eq!(names, vec!["GITHUB_PAT", "JWT_TOKEN"]);
        let last = body["messages"][3]["content"].as_str().unwrap();
        assert!(last.starts_with("call the api\n\n<rdr-redaction>"));
        assert!(last.contains("(GITHUB_PAT, JWT_TOKEN)"));
        // prefix untouched
        assert_eq!(body["messages"][1]["content"], "token [REDACTED_JWT_TOKEN_BY_LAYA] and [REDACTED_GITHUB_PAT_BY_LAYA]");
        // idempotent
        assert!(append_redaction_notice(&mut body).is_empty());
    }

    #[test]
    fn test_notice_on_tool_array_content_and_skips_assistant() {
        let mut body = json!({"messages": [
            {"role": "tool", "tool_call_id": "a", "content": [{"type": "text", "text": "AWS [REDACTED_AWS_KEY_ID_BY_LAYA]"}]}
        ]});
        assert_eq!(append_redaction_notice(&mut body), vec!["AWS_KEY_ID"]);
        assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 2);

        let mut prefill = json!({"messages": [
            {"role": "user", "content": "[REDACTED_JWT_TOKEN_BY_LAYA]"},
            {"role": "assistant", "content": "Sure"}
        ]});
        assert!(append_redaction_notice(&mut prefill).is_empty());
    }

    #[test]
    fn test_no_notice_without_placeholders() {
        let mut body = json!({"messages": [{"role": "user", "content": "hello"}]});
        assert!(append_redaction_notice(&mut body).is_empty());
        assert_eq!(body["messages"][0]["content"], "hello");
    }
}
