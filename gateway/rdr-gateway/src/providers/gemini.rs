use axum::http::{HeaderMap, HeaderValue};
use std::collections::HashMap;
use super::BackendTarget;

pub fn gemini_flash_paid(creds: &HashMap<String, String>, model_name: Option<&str>) -> Option<BackendTarget> {
    creds.get("GEMINI_API_KEY_PAID").map(|key| {
        let model = model_name.unwrap_or("gemini-3.8-flash");
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        BackendTarget {
            name: format!("Google {} (Student Grant Workhorse)", model),
            provider: "Google AI Studio (Paid)".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: model.to_string(),
            headers,
        }
    })
}

pub fn gemini_flash_free(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    creds.get("GEMINI_API_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        BackendTarget {
            name: "Google Gemini 3.5 Flash (Free Tier - 10k RPD / 1M Context)".into(),
            provider: "Google AI Studio (Free)".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: "gemini-3.5-flash".into(),
            headers,
        }
    })
}

pub fn gemini_flash_lite(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    creds.get("GEMINI_API_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        BackendTarget {
            name: "Google Gemini 3.5 Flash Lite (Free Fallback - 150k RPD)".into(),
            provider: "Google AI Studio (Free)".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: "gemini-3.5-flash-lite".into(),
            headers,
        }
    })
}

pub fn gemini_custom(creds: &HashMap<String, String>, model_name: &str) -> Option<BackendTarget> {
    let key = creds.get("GEMINI_API_KEY_PAID").or_else(|| creds.get("GEMINI_API_KEY"));
    key.map(|k| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", k)).unwrap());
        BackendTarget {
            name: format!("Google {}", model_name),
            provider: "Google AI Studio".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: model_name.to_string(),
            headers,
        }
    })
}

/// Any AI Studio model on the free key only, so a free-pool entry never bills the grant.
pub fn gemini_free_custom(creds: &HashMap<String, String>, model_name: &str) -> Option<BackendTarget> {
    creds.get("GEMINI_API_KEY").map(|key| {
        let mut headers = HeaderMap::new();
        headers.insert("Content-Type", HeaderValue::from_static("application/json"));
        headers.insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", key)).unwrap());
        BackendTarget {
            name: format!("Google {} (Free Tier)", model_name),
            provider: "Google AI Studio (Free)".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: model_name.to_string(),
            headers,
        }
    })
}
