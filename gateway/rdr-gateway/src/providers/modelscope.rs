use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

/// ModelScope serverless inference (OpenAI-compatible).
/// Reached through explicit `ms/<model>` or `modelscope/<model>` id.
pub const MODELSCOPE_INFERENCE_URL: &str = "https://api-inference.modelscope.cn/v1/chat/completions";

fn get_modelscope_key(creds: &HashMap<String, String>) -> Option<&str> {
    creds.get("MODELSCOPE_API")
        .or_else(|| creds.get("MODELSCOPE_API_TOKEN"))
        .or_else(|| creds.get("MODELSCOPE_API_KEY"))
        .map(String::as_str)
}

pub fn modelscope_model(creds: &HashMap<String, String>, model_name: &str) -> Option<BackendTarget> {
    let key = get_modelscope_key(creds)?;
    let mut headers = HeaderMap::new();
    headers.insert("Content-Type", HeaderValue::from_static("application/json"));
    if let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", key)) {
        headers.insert("Authorization", val);
    }
    headers.insert("User-Agent", HeaderValue::from_static("LayaGateway/1.0"));
    Some(BackendTarget {
        name: format!("ModelScope {}", model_name),
        provider: "ModelScope".into(),
        url: MODELSCOPE_INFERENCE_URL.into(),
        model: model_name.to_string(),
        headers,
    })
}
