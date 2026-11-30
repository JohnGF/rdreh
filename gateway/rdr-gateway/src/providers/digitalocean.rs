use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

/// DigitalOcean Gradient AI serverless inference (OpenAI-compatible).
/// Paid per token from account credit, so it is reached only through an
/// explicit `do/<model>` or `digitalocean/<model>` id, never the free pool.
pub const DO_INFERENCE_URL: &str = "https://inference.do-ai.run/v1/chat/completions";

pub fn digitalocean_model(creds: &HashMap<String, String>, model_name: &str) -> Option<BackendTarget> {
    creds.get("DO_INFERENCE_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        headers.insert("User-Agent", HeaderValue::from_static("LayaGateway/1.0"));
        BackendTarget {
            name: format!("DigitalOcean {}", model_name),
            provider: "DigitalOcean Gradient AI".into(),
            url: DO_INFERENCE_URL.into(),
            model: model_name.to_string(),
            headers,
        }
    })
}
