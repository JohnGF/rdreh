pub mod anthropic;
pub mod deepseek;
pub mod digitalocean;
pub mod gemini;
pub mod groq;
pub mod iaedu;
pub mod openai;
pub mod mistral;
pub mod modelscope;
pub mod openrouter;

use axum::http::HeaderMap;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct BackendTarget {
    pub name: String,
    pub provider: String,
    pub url: String,
    pub model: String,
    pub headers: HeaderMap,
}

/// The address a request to `url` is sent to. Always `url` in a normal build.
///
/// The `bench-upstream` feature redirects it to the mock in `LAYA_BENCH_UPSTREAM`,
/// for `rdr-routerbench`. It stays a build feature so that no release binary can
/// be told by its environment to send provider keys somewhere else. Backends keep
/// their real URLs, because routing reads the provider from them.
pub fn upstream_url(url: &str) -> String {
    #[cfg(feature = "bench-upstream")]
    if let (Ok(base), Some(rest)) = (std::env::var("LAYA_BENCH_UPSTREAM"), url.split("://").nth(1)) {
        return format!("{}/{rest}", base.trim_end_matches('/'));
    }
    url.to_string()
}

/// The `providers.toml` section a backend belongs to, by endpoint host.
pub fn section_for(b: &BackendTarget) -> Option<&'static str> {
    let host = b.url.split("://").nth(1)?.split('/').next()?;
    [
        ("api.deepseek.com", "deepseek"),
        ("generativelanguage.googleapis.com", "gemini"),
        ("api.groq.com", "groq"),
        ("openrouter.ai", "openrouter"),
        ("api.anthropic.com", "anthropic"),
        ("api.openai.com", "openai"),
        ("inference.do-ai.run", "digitalocean"),
        ("api.mistral.ai", "mistral"),
        ("api-inference.modelscope.cn", "modelscope"),
    ]
    .iter()
    .find(|(h, _)| host == *h)
    .map(|(_, s)| *s)
    .or_else(|| iaedu::is_iaedu(b).then_some("iaedu"))
}

pub fn resolve_explicit_model(
    model: &str,
    creds: &HashMap<String, String>,
) -> Option<BackendTarget> {
    let m = model.trim().trim_start_matches("laya/").to_string();

    // NOTE [HARDWARE THRESHOLD]: Local LLMs disabled to maintain a strict 0 VRAM policy
    // on the current RTX 2060 (6 GB). If the host GPU is upgraded to > 16 GB VRAM,
    // re-enable local llama-server (:18080) for running Qwen 2.5 Coder 14B/32B or R1-14B locally.
    let lower = m.to_lowercase();

    // IAedu agent API (one persona per key). `iaedu-relay` is the old opencode name.
    if lower == "iaedu" || lower.starts_with("iaedu/") || lower == "iaedu-relay" {
        return iaedu::iaedu_model(creds);
    }

    // 1. Direct Anthropic (Claude 3.5 / 3.7 / Haiku / Opus)
    if lower.starts_with("claude-") || lower.starts_with("anthropic/") {
        let clean = if lower.starts_with("anthropic/") { &m[10..] } else { &m };
        if let Some(target) = anthropic::anthropic_model(creds, clean) {
            return Some(target);
        }
        return openrouter::openrouter_model(creds, &format!("anthropic/{}", clean));
    }

    // 2. Direct OpenAI (GPT-4o, o1, o3-mini)
    if lower.starts_with("gpt-") || lower.starts_with("o1") || lower.starts_with("o3") || lower.starts_with("openai/") {
        let clean = if lower.starts_with("openai/") { &m[7..] } else { &m };
        if let Some(target) = openai::openai_model(creds, clean) {
            return Some(target);
        }
        return openrouter::openrouter_model(creds, &format!("openai/{}", clean));
    }

    // 3. DeepSeek Direct Wholesale
    if lower == "deepseek-chat" || lower == "deepseek-v3" || lower == "deepseek/deepseek-chat" {
        return deepseek::deepseek_v3(creds);
    }
    if lower == "deepseek-reasoner" || lower == "deepseek-r1" || lower == "deepseek/deepseek-r1" {
        return deepseek::deepseek_r1(creds);
    }

    // 4. Google Gemini & Gemma Direct (AI Studio)
    if lower.starts_with("gemini-") || lower.starts_with("google/gemini-") || lower.starts_with("gemma-") || lower.starts_with("google/gemma-") {
        let clean_model = if lower.starts_with("google/") { &m[7..] } else { &m };
        return gemini::gemini_custom(creds, clean_model);
    }

    // 5. Groq Cloud Direct
    if lower == "groq" || lower == "groq/free" {
        return groq::groq_free(creds);
    }
    // Only an explicit `groq/` prefix routes to Groq. Bare slugs such as
    // `openai/gpt-oss-120b` belong to OpenRouter, which serves many of the same
    // models, so substring matching here would silently misroute them.
    if lower.starts_with("groq/") {
        return groq::groq_custom(creds, &m[5..]);
    }

    // 5b. DigitalOcean Gradient AI: explicit prefix only. Its ids overlap with
    // OpenRouter slugs (`deepseek-v3`, `openai-gpt-oss-120b`), and it bills credit.
    if lower.starts_with("do/") {
        return digitalocean::digitalocean_model(creds, &m[3..]);
    }
    if lower.starts_with("digitalocean/") {
        return digitalocean::digitalocean_model(creds, &m[13..]);
    }

    // 6. OpenRouter Free Pool explicitly
    if lower == "openrouter/free" || lower == "free" {
        return openrouter::openrouter_free(creds);
    }

    // 6b. Paid open-weight coding presets
    if lower == "coder" || lower == "coding" {
        return openrouter::openrouter_coding_cheap(creds);
    }
    if lower == "coder-pro" || lower == "coding-pro" {
        return openrouter::openrouter_coding_premium(creds);
    }

    // 6c. Mistral AI direct (mistral-small-latest, mistral-large-4, codestral-latest, ministral-*, etc.)
    if lower.starts_with("mistral-")
        || lower.starts_with("mistral/")
        || lower.starts_with("codestral-")
        || lower.starts_with("ministral-")
        || lower.starts_with("magistral-")
    {
        let clean = if lower.starts_with("mistral/") { &m[7..] } else { &m };
        let clean = clean.trim_start_matches("mistralai/");
        return mistral::mistral_model(creds, clean);
    }

    // 6d. ModelScope Serverless Inference: explicit prefix only (`ms/...` or `modelscope/...`)
    if lower.starts_with("ms/") {
        return modelscope::modelscope_model(creds, &m[3..]);
    }
    if lower.starts_with("modelscope/") {
        return modelscope::modelscope_model(creds, &m[11..]);
    }

    // 7. OpenRouter (Handles any other slug: meta-llama/*, mistralai/*, etc.)
    openrouter::openrouter_model(creds, &m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> HashMap<String, String> {
        let mut c = HashMap::new();
        c.insert("OPENROUTER_API_KEY".into(), "sk-or-test".into());
        c.insert("GROQ_API_KEY".into(), "gsk-test".into());
        c.insert("DO_INFERENCE_KEY".into(), "do-test".into());
        c.insert("MODELSCOPE_API".into(), "ms-test".into());
        c
    }

    #[test]
    fn digitalocean_prefix_routes_to_gradient_inference() {
        for id in ["do/openai-gpt-oss-120b", "digitalocean/openai-gpt-oss-120b"] {
            let t = resolve_explicit_model(id, &creds()).expect("digitalocean");
            assert!(t.url.contains("inference.do-ai.run"), "got {}", t.url);
            assert_eq!(t.model, "openai-gpt-oss-120b");
            assert_eq!(section_for(&t), Some("digitalocean"));
        }
    }

    #[test]
    fn digitalocean_without_key_does_not_fall_through() {
        let mut c = creds();
        c.remove("DO_INFERENCE_KEY");
        assert!(resolve_explicit_model("do/deepseek-v3", &c).is_none());
    }

    #[test]
    fn coder_preset_resolves_to_paid_openrouter_engine() {
        let t = resolve_explicit_model("coder", &creds()).expect("coder preset");
        assert_eq!(t.model, "deepseek/deepseek-v4.1-flash");
        assert!(t.url.contains("openrouter.ai"));
    }

    #[test]
    fn coder_pro_preset_resolves_to_premium_engine() {
        let t = resolve_explicit_model("coder-pro", &creds()).expect("coder-pro preset");
        assert_eq!(t.model, "deepseek/deepseek-v4.1-flash-1017");
    }

    #[test]
    fn bare_open_weight_slug_stays_on_openrouter() {
        // Regression: `gpt-oss-120b` used to substring-match the Groq branch.
        let t = resolve_explicit_model("openai/gpt-oss-120b", &creds()).expect("slug");
        assert!(t.url.contains("openrouter.ai"), "got {}", t.url);
        assert_eq!(t.model, "openai/gpt-oss-120b");

        let t = resolve_explicit_model("z-ai/glm-5.3-flash", &creds()).expect("slug");
        assert!(t.url.contains("openrouter.ai"), "got {}", t.url);
    }

    #[test]
    fn explicit_groq_prefix_still_routes_to_groq() {
        let t = resolve_explicit_model("groq/llama-3.3-70b-versatile", &creds()).expect("groq");
        assert!(t.url.contains("groq.com"), "got {}", t.url);
        assert_eq!(t.model, "llama-3.3-70b-versatile");
    }

    #[test]
    fn modelscope_prefix_routes_to_modelscope_inference() {
        for id in ["ms/Qwen/Qwen2.5-Coder-32B-Instruct", "modelscope/deepseek-ai/DeepSeek-V3"] {
            let t = resolve_explicit_model(id, &creds()).expect("modelscope");
            assert!(t.url.contains("api-inference.modelscope.cn"), "got {}", t.url);
            assert_eq!(section_for(&t), Some("modelscope"));
        }
    }

    #[test]
    fn modelscope_without_key_does_not_fall_through() {
        let mut c = creds();
        c.remove("MODELSCOPE_API");
        assert!(resolve_explicit_model("ms/Qwen/Qwen2.5-Coder-32B-Instruct", &c).is_none());
    }
}
