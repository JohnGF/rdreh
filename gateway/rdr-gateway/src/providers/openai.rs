use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

pub fn openai_model(creds: &HashMap<String, String>, model: &str) -> Option<BackendTarget> {
    creds.get("OPENAI_API_KEY")
        .map(|k| k.trim())
        .filter(|k| !k.is_empty() && *k != "dummy" && !k.starts_with("dummy"))
        .map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        BackendTarget {
            name: format!("OpenAI Direct ({})", model),
            provider: "OpenAI Direct".into(),
            url: "https://api.openai.com/v1/chat/completions".into(),
            model: model.to_string(),
            headers,
        }
    })
}
