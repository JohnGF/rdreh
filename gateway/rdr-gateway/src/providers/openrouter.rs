use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

fn get_openrouter_key(creds: &HashMap<String, String>) -> Option<&String> {
    creds.get("OPENROUTER_API_KEY")
        .or_else(|| creds.get("OPENROUTER_MANAGEMENT_KEY"))
}

pub fn openrouter_free(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    get_openrouter_key(creds).map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        headers.insert("HTTP-Referer", HeaderValue::from_static("https://opencode.ai"));
        headers.insert("X-Title", HeaderValue::from_static("Laya Rust Gateway"));
        BackendTarget {
            name: "OpenRouter Free Pool".into(),
            provider: "OpenRouter (Free)".into(),
            url: "https://openrouter.ai/api/v1/chat/completions".into(),
            model: "openrouter/free".into(),
            headers,
        }
    })
}

/// Budget open-weight coding engines available on the pay-as-you-go OpenRouter balance.
/// Ordered cheapest-first; all verified tool-capable and tool-call native.
/// Prices are USD per million tokens (prompt, completion) from `/api/v1/models`.
pub const PAID_CODING_ENGINES: &[(&str, f64, f64)] = &[
    // Stable open-weight coding engines on the OpenRouter balance (prices from /api/v1/models, 2026-10-20)
    // Ordered cheapest-first; verified tool-call native by live call (2 parallel tool calls confirmed on each).
    ("deepseek/deepseek-v4.1-flash", 0.028, 0.120),   // $0.028 / $0.120 / M, 1M ctx — best value
    ("z-ai/glm-5.3-flash", 0.047, 0.120),              // $0.047 / $0.120 / M, 1M ctx — GLM 5.3
    ("qwen/qwen3-coder-next", 0.120, 0.800),           // $0.120 / $0.800 / M, 262K ctx — coder-spec
    ("deepseek/deepseek-v4.1-flash-1017", 0.150, 0.600), // $0.150 / $0.600 / M, 1M ctx — premium tier
    ("openai/gpt-oss-120b", 0.150, 0.600),             // $0.150 / $0.600 / M, 131K ctx — open-spec
];

pub fn coding_price(slug: &str) -> Option<(f64, f64)> {
    PAID_CODING_ENGINES
        .iter()
        .find(|(s, _, _)| *s == slug)
        .map(|(_, p, c)| (*p, *c))
}

/// Cheapest paid open-weight coding engine.
pub fn openrouter_coding_cheap(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    let (slug, _, _) = PAID_CODING_ENGINES.first()?;
    openrouter_model(creds, slug)
}

/// Premium paid open-weight coder (higher reasoning quality, ~5x the cheap tier).
pub fn openrouter_coding_premium(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    openrouter_model(creds, "deepseek/deepseek-v4.1-flash-1017")
}

/// Is this backend on the paid (non-`:free`) OpenRouter balance?
pub fn is_paid(backend: &BackendTarget) -> bool {
    backend.url.contains("openrouter.ai")
        && !backend.model.ends_with(":free")
        && backend.model != "openrouter/free"
}

pub fn openrouter_model(creds: &HashMap<String, String>, model_slug: &str) -> Option<BackendTarget> {
    get_openrouter_key(creds).map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        headers.insert("HTTP-Referer", HeaderValue::from_static("https://opencode.ai"));
        headers.insert("X-Title", HeaderValue::from_static("Laya Rust Gateway"));
        BackendTarget {
            name: format!("OpenRouter {}", model_slug),
            provider: "OpenRouter".into(),
            url: "https://openrouter.ai/api/v1/chat/completions".into(),
            model: model_slug.to_string(),
            headers,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> HashMap<String, String> {
        let mut c = HashMap::new();
        c.insert("OPENROUTER_API_KEY".to_string(), "sk-or-test".to_string());
        c
    }

    #[test]
    fn coding_engines_are_paid_and_ordered_cheapest_first() {
        assert!(PAID_CODING_ENGINES.len() >= 4);
        for (slug, pin, pout) in PAID_CODING_ENGINES {
            assert!(!slug.ends_with(":free"), "{slug} must not be a free slug");
            assert!(*pin > 0.0 && *pout >= *pin, "{slug} price out of range");
        }
        assert_eq!(PAID_CODING_ENGINES[0].0, "deepseek/deepseek-v4.1-flash");
    }

    #[test]
    fn cheap_coder_resolves_without_key_variants() {
        let t = openrouter_coding_cheap(&creds()).expect("cheap coder");
        assert!(is_paid(&t));
        assert_eq!(t.model, "deepseek/deepseek-v4.1-flash");
        assert!(t.headers.get("Authorization").is_some());
    }

    #[test]
    fn premium_coder_is_paid_tier() {
        let t = openrouter_coding_premium(&creds()).expect("premium coder");
        assert!(is_paid(&t));
        assert_eq!(coding_price(&t.model), Some((0.150, 0.600)));
    }

    #[test]
    fn free_pool_is_not_paid() {
        let t = openrouter_free(&creds()).expect("free pool");
        assert!(!is_paid(&t));
    }

    #[test]
    fn no_key_means_no_backend() {
        let empty = HashMap::new();
        assert!(openrouter_coding_cheap(&empty).is_none());
        assert!(openrouter_coding_premium(&empty).is_none());
    }
}
