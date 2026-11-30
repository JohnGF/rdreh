use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

pub fn groq_free(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    creds.get("GROQ_API_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        headers.insert("User-Agent", HeaderValue::from_static("LayaGateway/1.0"));
        BackendTarget {
            name: "Groq GPT-OSS 120B (Free LPU)".into(),
            provider: "Groq Cloud (Free)".into(),
            url: "https://api.groq.com/openai/v1/chat/completions".into(),
            model: "openai/gpt-oss-120b".into(),
            headers,
        }
    })
}

// Backward-compatible alias
pub fn groq_llama(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    groq_free(creds)
}

pub fn groq_custom(creds: &HashMap<String, String>, model_name: &str) -> Option<BackendTarget> {
    creds.get("GROQ_API_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        headers.insert("User-Agent", HeaderValue::from_static("LayaGateway/1.0"));
        BackendTarget {
            name: format!("Groq {}", model_name),
            provider: "Groq Cloud".into(),
            url: "https://api.groq.com/openai/v1/chat/completions".into(),
            model: model_name.to_string(),
            headers,
        }
    })
}
