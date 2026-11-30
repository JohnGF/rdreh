//! `/v1/laya/redact`: pause and resume outbound secret redaction at runtime.
//!
//! The pause lives in memory (`rdr_gateway::security`), so restarting the proxy
//! always turns redaction back on. Log scrubbing is never paused.

use axum::{extract::Json as JsonBody, response::IntoResponse, Json};
use rdr_gateway::RedactPause;
use serde::Deserialize;
use serde_json::{json, Value};

/// Default pause when no duration is given.
const DEFAULT_PAUSE_MINUTES: u64 = 15;

pub(crate) fn pause_json(p: RedactPause) -> Value {
    match p {
        RedactPause::Active => json!({ "redaction": "active" }),
        RedactPause::PausedFor { remaining_secs } => {
            json!({ "redaction": "paused", "remaining_secs": remaining_secs })
        }
        RedactPause::PausedUntilResumed => json!({ "redaction": "paused", "until": "resumed" }),
    }
}

pub(crate) async fn redact_status() -> impl IntoResponse {
    Json(pause_json(rdr_gateway::redaction_pause()))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PauseRequest {
    /// Minutes to pause; default 15. Ignored when `until_resumed` is set.
    minutes: Option<u64>,
    /// Pause until `/v1/laya/redact/resume` is called.
    #[serde(default)]
    until_resumed: bool,
}

pub(crate) async fn redact_pause(body: Option<JsonBody<PauseRequest>>) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    let duration = (!req.until_resumed).then(|| {
        std::time::Duration::from_secs(req.minutes.unwrap_or(DEFAULT_PAUSE_MINUTES).max(1) * 60)
    });
    Json(pause_json(rdr_gateway::pause_redaction(duration)))
}

pub(crate) async fn redact_resume() -> impl IntoResponse {
    Json(pause_json(rdr_gateway::resume_redaction()))
}
