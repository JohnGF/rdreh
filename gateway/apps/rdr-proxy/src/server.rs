//! Axum router for the proxy: routes, body limit, shared state.

use crate::handlers::{
    anthropic::anthropic_messages,
    cache::{arm_keepalive, cache_stats, cache_status, release_keepalive},
    chat::chat_completions,
    credentials::{list_credentials, reset_all_credentials, reset_credential},
    free_pool::{
        blacklist_models, clear_model_policy, free_pool_status, get_model_policy, unblacklist_models,
        unwhitelist_models, whitelist_models,
    },
    gemini_proxy::gemini_v1beta,
    models::list_models,
    redact::{redact_pause, redact_resume, redact_status},
    system::{health, history, ingest_history},
};
use crate::state::AppState;
use axum::{
    extract::DefaultBodyLimit,
    routing::{get, post},
    Router,
};

pub(crate) fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/", get(health))
        .route("/history", get(history).post(ingest_history))
        .route("/cache", get(cache_status))
        .route("/cache-stats", get(cache_stats))
        .route("/free-pool", get(free_pool_status))
        .route("/cache/{id}/keepalive", post(arm_keepalive))
        .route("/cache/{id}/release", post(release_keepalive))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(anthropic_messages))
        .route("/messages", post(anthropic_messages))
        .route("/v1/gemini/{*path}", get(gemini_v1beta).post(gemini_v1beta))
        .route("/v1/laya/credentials", get(list_credentials))
        .route("/v1/laya/credentials/reset", post(reset_all_credentials))
        .route(
            "/v1/laya/credentials/reset/{tag}",
            post(reset_credential),
        )
        .route("/v1/laya/redact", get(redact_status))
        .route("/v1/laya/redact/pause", post(redact_pause))
        .route("/v1/laya/redact/resume", post(redact_resume))
        .route("/v1/laya/models/policy", get(get_model_policy))
        .route("/v1/laya/models/blacklist", post(blacklist_models))
        .route("/v1/laya/models/unblacklist", post(unblacklist_models))
        .route("/v1/laya/models/whitelist", post(whitelist_models))
        .route("/v1/laya/models/unwhitelist", post(unwhitelist_models))
        .route("/v1/laya/models/policy/clear", post(clear_model_policy))
        .layer(DefaultBodyLimit::max(100 * 1024 * 1024))
        .with_state(state)
}
