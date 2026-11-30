use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

pub fn deepseek_v3(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    creds.get("DEEPSEEK_API_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        BackendTarget {
            name: "DeepSeek V3 (Chat Wholesale - $0.27/M)".into(),
            provider: "DeepSeek Direct".into(),
            url: "https://api.deepseek.com/chat/completions".into(),
            model: "deepseek-chat".into(),
            headers,
        }
    })
}

pub fn deepseek_r1(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    creds.get("DEEPSEEK_API_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        BackendTarget {
            name: "DeepSeek R1 (Reasoner Wholesale - $0.55/M)".into(),
            provider: "DeepSeek Direct".into(),
            url: "https://api.deepseek.com/chat/completions".into(),
            model: "deepseek-reasoner".into(),
            headers,
        }
    })
}
