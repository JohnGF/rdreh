//! Pass-through proxy for Google Gemini v1beta endpoints (e.g. Batch API).

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderValue, Method, StatusCode},
    response::Response,
};
use axum::body::Body;

use crate::state::AppState;

pub(crate) async fn gemini_v1beta(
    State(state): State<AppState>,
    method: Method,
    Path(path): Path<String>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)> {
    let key = state
        .credentials
        .get("GEMINI_API_KEY_PAID")
        .or_else(|| state.credentials.get("GEMINI_API_KEY"))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| (StatusCode::BAD_GATEWAY, "No GEMINI_API_KEY configured".to_string()))?;

    let clean_path = path.trim_start_matches('/');
    let url = format!("https://generativelanguage.googleapis.com/v1beta/{clean_path}");
    let mut req = state
        .client
        .request(method, &url)
        .header("x-goog-api-key", key)
        .header("Content-Type", "application/json");
    if !body.is_empty() {
        req = req.body(body);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    let mut out = Response::new(Body::from(bytes));
    *out.status_mut() = status;
    out.headers_mut()
        .insert("Content-Type", HeaderValue::from_static("application/json"));
    Ok(out)
}
