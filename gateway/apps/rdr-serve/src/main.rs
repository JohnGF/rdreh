//! `rdr-serve`: HTTP surface for the Rust routing policy, guardrails and inference.
//!
//! `/v1/systemone` runs the decision model in-process for the `english` checkpoint. The
//! Python fallback remains available for checkpoints that are not exported to ONNX
//! (`multilingual`, `typed-decisions`); an unavailable backend is an explicit error, never
//! a fabricated verdict.
//!
//! Environment:
//!   LAYA_INFERENCE      `auto` (default), `rust`, or `python`
//!                         auto   - use the Rust engine for English, proxy other checkpoints
//!                         rust   - never proxy; unavailable inference is an error
//!                         python - always proxy (previous behaviour)
//!   LAYA_PY_BASE_URL    Python fallback base URL (default `http://127.0.0.1:8000`)
//!   LAYA_MODEL_DIR      Decision-model directory (default: the crate's `model_assets`)

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use serde_json::{json, Map, Value};
use tracing_subscriber::EnvFilter;

use rdr_inference::{Device as InferenceDevice, Engine};
use rdr_routing::guardrails::{self, GuardrailError};
use rdr_routing::policy::{self, RouteOptions, RouteDecision};

const COMPONENT: &str = "rdr-serve";
const DEFAULT_PY_BASE_URL: &str = "http://127.0.0.1:8000";

#[derive(Parser, Debug)]
#[command(
    name = "rdr-serve",
    about = "Laya routing policy and guardrails over HTTP (inference stays in Python)"
)]
struct Args {
    /// Address to bind, e.g. 127.0.0.1:8080.
    #[arg(long, default_value = "127.0.0.1:8080")]
    bind: String,

    /// Inference device: auto, cpu, or cuda. Overrides LAYA_DEVICE.
    #[arg(long)]
    device: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InferenceMode {
    Auto,
    Rust,
    Python,
}

impl InferenceMode {
    fn from_env() -> Self {
        if std::env::var("LAYA_RUST_INFERENCE")
            .map(|value| value.trim() == "1")
            .unwrap_or(false)
        {
            return Self::Rust;
        }
        match std::env::var("LAYA_INFERENCE")
            .unwrap_or_else(|_| "auto".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "rust" => Self::Rust,
            "python" => Self::Python,
            _ => Self::Auto,
        }
    }
}

struct AppState {
    http: reqwest::Client,
    py_base_url: String,
    inference_mode: InferenceMode,
    engine: Option<Engine>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let py_base_url =
        std::env::var("LAYA_PY_BASE_URL").unwrap_or_else(|_| DEFAULT_PY_BASE_URL.to_string());
    let inference_mode = InferenceMode::from_env();
    let device_arg = args
        .device
        .clone()
        .or_else(|| std::env::var("LAYA_DEVICE").ok());
    let device = InferenceDevice::parse(device_arg.as_deref().unwrap_or("auto"))?;
    let engine = if inference_mode == InferenceMode::Python {
        None
    } else {
        match Engine::load_with_device(device) {
            Ok(engine) => {
                tracing::info!("Rust decision engine loaded");
                Some(engine)
            }
            Err(err) => {
                tracing::warn!(error = %err, "Rust decision engine unavailable");
                None
            }
        }
    };

    let http = reqwest::Client::builder()
        // A cold Python load costs seconds; a hung request should still not hold a connection
        // forever.
        .timeout(Duration::from_secs(600))
        .build()?;
    let state = Arc::new(AppState {
        http,
        py_base_url: py_base_url.clone(),
        inference_mode,
        engine,
    });

    let engine_loaded = state.engine.is_some();
    let effective_device = state.engine.as_ref().map(|e| e.device()).unwrap_or(device);
    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/systemone", post(systemone))
        .route("/v1/route", post(route_only))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&args.bind).await?;
    tracing::info!(
        bind = %args.bind,
        py_base_url = %py_base_url,
        inference = ?inference_mode,
        engine = engine_loaded,
        device = ?effective_device,
        "rdr-serve listening"
    );
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let device = state
        .engine
        .as_ref()
        .map(|engine| format!("{:?}", engine.device()))
        .unwrap_or_else(|| "none".to_string());
    Json(json!({
        "status": "ok",
        "component": COMPONENT,
        "version": env!("CARGO_PKG_VERSION"),
        "inference": format!("{:?}", state.inference_mode),
        "device": device,
    }))
}

/// Proxy `/v1/systemone` to the Python backend, or fail explicitly when Rust inference is asked
/// for. Inference is not ported, so this never invents a decision.
async fn systemone(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let parsed = match RequestBody::parse(&body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };

    // Same limits as serve._check_request_limits: both `state` and `questions` are required.
    let state_field = (!parsed.state.is_null()).then_some(&parsed.state);
    if let Err(err) = guardrails::validate_request(state_field, parsed.questions.as_ref()) {
        return guardrail_response(&err);
    }

    // The policy runs on every request so the Rust path is exercised even while Python serves.
    let empty = Map::new();
    let questions = parsed.questions.as_ref().unwrap_or(&empty);
    let decision = match policy::route(&parsed.state, questions, &parsed.options) {
        Ok(decision) => decision,
        Err(err) => return bad_request("invalid_routing_options", &err.to_string()),
    };
    tracing::debug!(
        model = %decision.model,
        reason = %decision.reason,
        "rust route decision"
    );

    // 1. Native Rust inference for the checkpoint that is exported to ONNX.
    if let Some(engine) = state.engine.as_ref() {
        if decision.model == "english" {
            return match engine.predict(&parsed.state, questions) {
                Ok(prediction) => {
                    let mut body = prediction.to_json();
                    body["routing"] = routing_block(&decision, &parsed.state);
                    Json(body).into_response()
                }
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "error": "inference_failed",
                        "detail": err.to_string(),
                        "component": COMPONENT,
                        "route": {
                            "model": decision.model,
                            "reason": decision.reason,
                        },
                    })),
                )
                    .into_response(),
            };
        }
    }

    // 2. Checkpoints without a Rust export are served by the Python fallback, or fail
    //    explicitly when the operator asked for Rust-only inference.
    match state.inference_mode {
        InferenceMode::Rust => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "error": "checkpoint_not_ported",
                "detail": format!(
                    "checkpoint '{}' has no Rust ONNX export; run with LAYA_INFERENCE=auto \
                     and start rdr-serve-python to serve it",
                    decision.model
                ),
                "component": COMPONENT,
                "route": {
                    "model": decision.model,
                    "reason": decision.reason,
                },
            })),
        )
            .into_response(),
        InferenceMode::Auto | InferenceMode::Python => {
            if state.engine.is_none() && state.inference_mode == InferenceMode::Auto {
                tracing::debug!("no Rust engine; proxying to the Python fallback");
            }
            proxy_systemone(&state, &headers, body).await
        }
    }
}

/// The `routing` block Python's service returns alongside the answers.
fn routing_block(decision: &RouteDecision, state: &Value) -> Value {
    let repo = match decision.model.as_str() {
        "multilingual" => "convaiinnovations/rdr-multilingual",
        "typed-decisions" => "convaiinnovations/rdr-typed-decisions",
        _ => "convaiinnovations/laya",
    };
    json!({
        "model": decision.model,
        "repo": repo,
        "reason": decision.reason,
        "detection": policy::analyse(state),
        "workflow": null,
    })
}

/// Guardrails plus the Rust policy decision. No inference, no proxy.
async fn route_only(body: Bytes) -> Response {
    let parsed = match RequestBody::parse(&body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };

    if let Err(err) = guardrails::check_state(&parsed.state) {
        return guardrail_response(&err);
    }
    if let Some(questions) = parsed.questions.as_ref() {
        if let Err(err) = guardrails::check_questions(questions) {
            return guardrail_response(&err);
        }
    }

    let empty = Map::new();
    let questions = parsed.questions.as_ref().unwrap_or(&empty);
    match policy::route(&parsed.state, questions, &parsed.options) {
        Ok(decision) => {
            let detection = policy::analyse(&parsed.state);
            Json(json!({
                "model": decision.model,
                "reason": decision.reason,
                "detection": detection,
            }))
            .into_response()
        }
        Err(err) => bad_request("invalid_routing_options", &err.to_string()),
    }
}

/// The parts of a `/v1/systemone` body this service understands. Unknown fields are ignored.
struct RequestBody {
    state: Value,
    questions: Option<Map<String, Value>>,
    options: RouteOptions,
}

impl RequestBody {
    fn parse(body: &Bytes) -> Result<Self, Response> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|err| bad_request("invalid_json", &format!("invalid JSON body: {err}")))?;
        let Value::Object(mut map) = value else {
            return Err(bad_request(
                "invalid_body",
                "request body must be a JSON object",
            ));
        };

        let state = map.remove("state").unwrap_or(Value::Null);
        let questions = match map.remove("questions") {
            None | Some(Value::Null) => None,
            Some(Value::Object(questions)) => Some(questions),
            Some(_) => {
                return Err(guardrail_response(&GuardrailError::InvalidQuestions));
            }
        };

        let string = |key: &str, map: &Map<String, Value>| {
            map.get(key).and_then(Value::as_str).map(str::to_string)
        };
        let options = RouteOptions {
            model: string("model", &map),
            task: string("task", &map),
            lang: string("lang", &map),
            lang_guess: string("lang_guess", &map),
            router_lang_guess: None,
            // An explicit opt-in, exactly as `Router(auto_task_detection=True)` is in Python.
            auto_task_detection: map
                .get("auto_task_detection")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };

        Ok(Self {
            state,
            questions,
            options,
        })
    }
}

async fn proxy_systemone(state: &AppState, headers: &HeaderMap, body: Bytes) -> Response {
    let url = format!(
        "{}/v1/systemone",
        state.py_base_url.trim_end_matches('/')
    );
    let mut request = state
        .http
        .post(&url)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.to_vec());
    if let Some(authorization) = headers.get(header::AUTHORIZATION) {
        request = request.header(header::AUTHORIZATION, authorization.clone());
    }

    let upstream = match request.send().await {
        Ok(response) => response,
        Err(err) => {
            tracing::error!(%url, error = %err, "python fallback unreachable");
            return bad_gateway(
                "python_fallback_unreachable",
                &format!("could not reach the Python backend at {url}: {err}"),
            );
        }
    };

    let status = upstream.status();
    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = match upstream.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            return bad_gateway(
                "python_fallback_read_failed",
                &format!("could not read the Python response from {url}: {err}"),
            );
        }
    };

    let mut response = Response::builder()
        .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY));
    if let Some(content_type) = content_type {
        response = response.header(header::CONTENT_TYPE, content_type);
    }
    response
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn guardrail_response(err: &GuardrailError) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::BAD_REQUEST);
    (status, Json(json!({ "error": err.code(), "detail": err.detail() }))).into_response()
}

fn bad_request(code: &str, detail: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": code, "detail": detail })),
    )
        .into_response()
}

fn bad_gateway(code: &str, detail: &str) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": code, "detail": detail })),
    )
        .into_response()
}
