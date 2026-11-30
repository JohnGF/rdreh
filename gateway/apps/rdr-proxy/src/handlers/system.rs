use crate::prelude::*;
use crate::state::AppState;

pub(crate) async fn history(State(state): State<AppState>) -> impl IntoResponse {
    let hist = state.history.lock().unwrap().clone();
    Json(json!({
        "total_recorded": hist.len(),
        "recent_calls": hist
    }))
}

pub(crate) async fn ingest_history(
    State(state): State<AppState>,
    Json(record): Json<CallRecord>,
) -> impl IntoResponse {
    let mut hist = state.history.lock().unwrap();
    hist.insert(0, record);
    if hist.len() > 50 {
        hist.truncate(50);
    }
    Json(json!({"status": "ok"}))
}

pub(crate) async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let embedded_ok = state.embedded_model.is_some();
    let account_states = state.account_states.lock().unwrap().clone();

    let tier_mode = match crate::tier::mode() {
        crate::tier::TierMode::Rules => "rules",
        crate::tier::TierMode::Shadow => "shadow",
        crate::tier::TierMode::Model => "model",
    };
    let tier_info = match (crate::tier::mode(), state.embedded_model.as_ref()) {
        (crate::tier::TierMode::Rules, _) => "rules mode, 0 VRAM".to_string(),
        (mode, Some(m)) => match m.device {
            rdr_gateway::TierDevice::Cuda => format!("{mode:?} mode, fp16 tier model, ~1.1 GB VRAM").to_lowercase(),
            rdr_gateway::TierDevice::Cpu => format!("{mode:?} mode, ONNX CPU, 0 VRAM").to_lowercase(),
            rdr_gateway::TierDevice::Auto => format!("{mode:?} mode, ONNX auto, ~1.1 GB VRAM").to_lowercase(),
        },
        (mode, None) => format!("{mode:?} mode, classifier disabled").to_lowercase(),
    };

    Json(json!({
        "status": "online",
        "gateway_engine": "Rust (Hyper/Tokio/Axum) [Universal Harness Architecture]",
        "tier_mode": tier_mode,
        "tier_info": tier_info,
        "embedded_system1_model": if embedded_ok { "active (in-memory ONNX AVX2)" } else { "disabled" },
        "response_cache": "active (exact SHA-256 in-memory LRU)",
        "concurrency_limiter": "active (tokio semaphores)",
        "rate_limit_circuit_breaker": "active (dynamic 429 Retry-After cooldown)",
        "rate_limit_cooldowns_active": state.cooldowns.lock().unwrap().len(),
        "dlp_scrubber": crate::handlers::redact::pause_json(rdr_gateway::redaction_pause()),
        "no_credits_count": account_states.len(),
        "no_credits_credentials": account_states,
        "detected_keys": {
            "gemini_free": state.credentials.contains_key("GEMINI_API_KEY"),
            "gemini_paid": state.credentials.contains_key("GEMINI_API_KEY_PAID"),
            "deepseek": state.credentials.contains_key("DEEPSEEK_API_KEY"),
            "groq": state.credentials.contains_key("GROQ_API_KEY"),
            "openrouter": state.credentials.contains_key("OPENROUTER_API_KEY"),
            "anthropic": state.credentials.get("CLAUDE_API_KEY").map(|k| k != "dummy" && !k.starts_with("dummy")).unwrap_or(false),
            "openai": state.credentials.get("OPENAI_API_KEY").map(|k| k != "dummy" && !k.starts_with("dummy")).unwrap_or(false),
            "mistral": state.credentials.get("MISTRAL_API_KEY").map(|k| k != "dummy" && !k.starts_with("dummy")).unwrap_or(false),
            "modelscope": state.credentials.contains_key("MODELSCOPE_API")
                || state.credentials.contains_key("MODELSCOPE_API_TOKEN")
                || state.credentials.contains_key("MODELSCOPE_API_KEY")
        }
    }))
}
