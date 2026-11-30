//! Inference adapter for the ported `rdr_*` tool layer.
//!
//! The decision model is served by `rdr-serve` on 8791. This module makes the
//! boundary explicit: it fetches a prediction when the operator has the server
//! running, and returns [`ToolErrorCode::Unavailable`] otherwise. It never
//! synthesises an `answers` object, and it never infers a device.
//!
//! `Predictor` is synchronous by design (`rdr-agent` stays runtime-agnostic),
//! so the async HTTP call happens first and [`PrecomputedPredictor`] replays
//! the result. That keeps the tool layer pure and avoids blocking inside a
//! Tokio runtime.

use std::time::Duration;

use rdr_agent::tools::{Predictor, ToolError, ToolErrorCode};
use serde_json::{json, Map, Value};

/// Where inference is served.
///
/// Defaults to the Rust `rdr-serve` on 8791, which answers English natively
/// and proxies other checkpoints to the Python fallback itself. `LAYA_PY_BASE_URL`
/// is still honoured for callers that point directly at the Python service.
pub const DEFAULT_INFER_URL: &str = "http://127.0.0.1:8791";

/// A prediction fetched before the synchronous tool call runs.
///
/// The payload is either the backend's answer object or the exact error the
/// backend produced. Replaying it keeps `rdr_predict`'s retry/validation logic
/// intact without a second network call.
pub struct PrecomputedPredictor {
    payload: Result<Value, ToolError>,
}

impl PrecomputedPredictor {
    pub fn new(payload: Result<Value, ToolError>) -> Self {
        Self { payload }
    }
}

impl Predictor for PrecomputedPredictor {
    fn predict(
        &self,
        _checkpoint: &str,
        _state: &Value,
        _questions: &Map<String, Value>,
    ) -> Result<Value, ToolError> {
        self.payload.clone()
    }
}

/// Ask the inference server for one forward pass.
///
/// A missing backend is an `unavailable` error carrying the URL, so an operator
/// can tell "no fallback running" apart from "the model rejected the input".
/// If targeting local `rdr-serve` and the port is down, an auto-spinup attempt
/// via `systemctl --user start rdr-serve` is made before failing.
pub async fn fetch_prediction(
    checkpoint: &str,
    state: &Value,
    questions: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let base = std::env::var("LAYA_INFER_URL")
        .or_else(|_| std::env::var("LAYA_PY_BASE_URL"))
        .unwrap_or_else(|_| DEFAULT_INFER_URL.to_string());
    let url = format!("{}/v1/systemone", base.trim_end_matches('/'));

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|err| {
            ToolError::new(
                ToolErrorCode::Unavailable,
                format!("could not build the inference client: {err}"),
            )
        })?;

    let body = json!({
        "state": state,
        "questions": questions,
        "model": checkpoint,
    });

    let response = match client.post(&url).json(&body).send().await {
        Ok(resp) => resp,
        Err(initial_err) => {
            let auto_spinup_enabled = std::env::var("LAYA_AUTO_SPINUP")
                .map(|v| v != "0" && v != "false" && v != "no")
                .unwrap_or(true);

            let is_default_local = base == DEFAULT_INFER_URL || base.ends_with(":8791");

            if auto_spinup_enabled && is_default_local && try_autostart_backend(&base).await {
                client.post(&url).json(&body).send().await.map_err(|retry_err| {
                    ToolError::new(
                        ToolErrorCode::Unavailable,
                        format!(
                            "inference backend unreachable at {url} after auto-spinup: {retry_err}."
                        ),
                    )
                })?
            } else {
                return Err(ToolError::new(
                    ToolErrorCode::Unavailable,
                    format!(
                        "inference backend unreachable at {url}: {initial_err}. \
                         Start it with `systemctl --user start rdr-serve` \
                         (or `rdr-serve-python` for the Python fallback)."
                    ),
                ));
            }
        }
    };

    let status = response.status();
    let payload: Value = response.json().await.map_err(|err| {
        ToolError::new(
            ToolErrorCode::Unavailable,
            format!("inference backend at {url} returned an unreadable body: {err}"),
        )
    })?;

    if !status.is_success() {
        return Err(ToolError::new(
            ToolErrorCode::Unavailable,
            format!("inference backend at {url} returned {status}: {payload}"),
        ));
    }

    if payload.get("answers").and_then(Value::as_object).is_none() {
        return Err(ToolError::new(
            ToolErrorCode::Unavailable,
            format!("inference backend at {url} returned no answers object: {payload}"),
        ));
    }

    Ok(payload)
}

/// Attempt to start the local `rdr-serve` service via systemd and await readiness.
async fn try_autostart_backend(base: &str) -> bool {
    tracing::info!(
        "inference backend unreachable on {}; attempting auto-spinup via systemctl --user start rdr-serve",
        base
    );

    let start_result = tokio::process::Command::new("systemctl")
        .args(["--user", "start", "rdr-serve"])
        .status()
        .await;

    match start_result {
        Ok(status) if status.success() => {
            let health_url = format!("{}/health", base.trim_end_matches('/'));
            let probe_client = match reqwest::Client::builder()
                .timeout(Duration::from_millis(500))
                .build()
            {
                Ok(c) => c,
                Err(_) => return false,
            };

            // Wait up to 6 seconds for health check (30 iterations * 200ms)
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if let Ok(resp) = probe_client.get(&health_url).send().await {
                    if resp.status().is_success() {
                        tracing::info!(
                            "inference backend responsive at {} after auto-spinup",
                            health_url
                        );
                        return true;
                    }
                }
            }
            tracing::warn!("auto-spinup of rdr-serve timed out waiting for {}", health_url);
            false
        }
        Ok(status) => {
            tracing::warn!(
                "systemctl --user start rdr-serve exited with code {:?}",
                status.code()
            );
            false
        }
        Err(err) => {
            tracing::warn!("failed to invoke systemctl: {}", err);
            false
        }
    }
}
