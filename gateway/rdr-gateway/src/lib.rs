pub mod cache;
pub mod clock;
pub mod config;
pub mod credentials;
pub mod providers;
pub mod routing;
pub mod security;

pub use cache::{CachedResponse, ResponseCache};
pub use config::load_credentials;
pub use credentials::{
    backend_cooldown_key, classify_backend_error, credential_key, credential_tag, drop_cooldowns_for_tag,
    credential_is_exhausted, extract_error_detail, extract_retry_after, handle_backend_error,
    handle_transport_failure, is_context_overflow, Budgets, Failover,
    load_account_states,
    merge_cooldown, persist_account_states, prune_account_states, record_account_state, reset_account_state,
    AccountState, CooldownClass, CredentialTracking, DisabledKeyView, DisabledKeys,
};
pub use rdr_mcp::gating::{
    filter_tools_by_prompt, get_tools_for_categories, record_route_activation, tool_category_map,
};
pub use providers::{resolve_explicit_model, BackendTarget};
pub use routing::{
    anthropic::{anthropic_request_to_openai, openai_response_to_anthropic, ManagedAnthropicStream, OpenAiToAnthropicStreamState},
    catalog::load_active_routing,
    context_chars,
    concurrency::ProviderLimiter,
    extract_prompt,
    free_pool::context_window,
    get_model_context_thresholds,
    heuristics::check_runaway_loop,
    neural::{evaluate_tier, load_embedded_model, EmbeddedModel, TierDevice},
    resolve_tier_backend, sanitize_history, sanitize_payload,
    stream::{
        chunk_has_finish_reason, chunk_has_malformed_function_call, chunk_has_visible_tokens,
        rewrite_sse_finish_reason, ManagedStream,
    },
    tool_adapter::{
        declared_tool_names, extract_all_pseudo_tool_calls, extract_all_tool_calls_for_client,
        extract_pseudo_tool_call, is_potential_tool_call_start,
        normalize_tool_name, synthesize_tool_call_sse, synthesize_tool_calls_sse, ExtractedToolCall,
    },
    CallRecord,
};
pub use security::{scrub_json_value, scrub_json_value_with, scrub_secrets, scrub_secrets_with, RedactPolicy, RedactPause, pause_redaction, resume_redaction, redaction_pause};
