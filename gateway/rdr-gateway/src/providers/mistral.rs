use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

fn mistral_headers(key: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("Content-Type", HeaderValue::from_static("application/json"));
    headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
    headers
}

pub fn mistral_model(creds: &HashMap<String, String>, model: &str) -> Option<BackendTarget> {
    let key = creds.get("MISTRAL_API_KEY")?;
    let name = if model.contains("large") {
        "Mistral Large (Direct)".into()
    } else {
        format!("Mistral {} (Direct)", model)
    };
    Some(BackendTarget {
        name,
        provider: "Mistral AI".into(),
        url: "https://api.mistral.ai/v1/chat/completions".into(),
        model: model.to_string(),
        headers: mistral_headers(key),
    })
}

pub fn mistral_small(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    mistral_model(creds, "mistral-small-latest")
}

pub fn mistral_large(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    mistral_model(creds, "mistral-large-4")
}
