//! Orchestration surfaces that sit above routing and below inference.
//!
//! `rdr-agent` mirrors the Python modules that need no model weights:
//!
//! * [`hooks`] — `laya/hooks.py`: observe or shape a call at its lifecycle points.
//! * [`presets`] — `laya/presets.py`: the preset registry and the deterministic
//!   agent-facing resolvers. The question builders themselves live in
//!   [`rdr_routing::presets`] and are re-exported through [`presets::Preset`].
//! * [`email`] — `laya/email.py`: body cleaning and state construction.
//! * [`tools`] — `laya/mcp/tools.py`: the `rdr_*` tool layer as typed, pure
//!   functions. Transport (JSON-RPC, MCP) is an app concern.
//!
//! The crate deliberately depends on nothing but `rdr-types` and
//! `rdr-routing`: loading a checkpoint is [`tools::Predictor`]'s problem, not
//! this crate's.

pub mod email;
pub mod hooks;
pub mod presets;
pub mod tools;

pub use email::{EmailState, clean_email_body, email_state};
pub use hooks::{
    HOOK_EVENTS, Hook, HookChain, HookChainError, HookError, HookEvent, HookRunError,
    PredictContext, Usage, aggregate_usage, default_hooks, set_default_hooks,
};
pub use presets::{
    AgyPlan, NoulLabelError, OpenCodePlan, OpenRouterPlan, PRESET_ALIASES, Preset, noul_labels,
    resolve_agy_model, resolve_opencode_model, resolve_openrouter_model, resolve_openrouter_plan,
};
pub use tools::{
    Model, PredictResult, Predictor, PresetResult, PresetTarget, RouteResult, RoutingSummary,
    ShortlistToolResult, ToolError, ToolErrorCode, detect_platform, rdr_dispatch, rdr_predict,
    rdr_preset, rdr_route, rdr_shortlist, preset_names, validate_model, validate_preset,
    validate_questions, validate_state,
};
