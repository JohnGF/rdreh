use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

pub fn anthropic_model(creds: &HashMap<String, String>, model: &str) -> Option<BackendTarget> {
    creds.get("CLAUDE_API_KEY")
        .map(|k| k.trim())
        .filter(|k| !k.is_empty() && *k != "dummy" && !k.starts_with("dummy"))
        .map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("x-api-key", HeaderValue::from_str(key).unwrap());
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert("anthropic-beta", HeaderValue::from_static("prompt-caching-2024-07-31"));
        // Org-level keys are rejected with 400 unless a workspace is named.
        if let Some(ws) = creds.get("CLAUDE_WORKSPACE_ID").map(|w| w.trim()).filter(|w| !w.is_empty()) {
            if let Ok(v) = HeaderValue::from_str(ws) {
                headers.insert("anthropic-workspace-id", v);
            }
        }
        BackendTarget {
            name: format!("Anthropic Direct ({})", model),
            provider: "Anthropic Direct".into(),
            url: "https://api.anthropic.com/v1/messages".into(),
            model: model.to_string(),
            headers,
        }
    })
}
