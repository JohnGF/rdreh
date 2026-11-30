//! The Laya decision surface: request guardrails, language detection, checkpoint routing,
//! embedding shortlisting, schema-planned decisions and the routing question builders.
//!
//! These modules are a faithful Rust port of the routing policy that used to live only in
//! Python (`laya/router.py`, `laya/lang.py`, `laya/shortlist.py`, `laya/structured.py`,
//! `laya/presets.py`) plus the HTTP guardrails from `laya/serve.py`. Model inference is
//! deliberately *not* ported and must never appear here: this crate builds, tests and runs with
//! no model weights, no ONNX runtime and no tokenizer. The one unavoidable model call, the
//! shortlist embedding, sits behind [`shortlist::Embedder`] with [`shortlist::NoEmbedder`] as
//! the explicit "no backend" implementation.

pub mod guardrails;
pub mod lang;
pub mod policy;
pub mod presets;
pub(crate) mod pycompat;
pub mod shortlist;
pub mod structured;

pub use guardrails::{
    GuardrailError, MAX_QUESTIONS, MAX_STATE_CHARS, check_questions, check_state,
    serialized_state_chars, validate_request,
};
pub use lang::{Detection, analyse, is_english};
pub use policy::{
    CHECKPOINTS, ENGLISH, MULTILINGUAL, PolicyError, RouteDecision, RouteOptions, TYPED_DECISIONS,
    english_from_code, match_typed_decisions_workflow, normalise_name, question_schema, route,
};
pub use presets::{
    agy_route_questions, email_questions, guard_questions, moderation_questions,
    openroute_fast_questions, openroute_questions, openrouter_questions, router_questions,
    triage_questions,
};
pub use shortlist::{
    DEFAULT_SHORTLIST_K, Embedder, NoEmbedder, RankOutcome, ShortlistError, ShortlistResult,
    cosine, criteria_items, option_texts, query_text, rank, shortlist_choice, shortlist_questions,
};
pub use structured::{
    DecisionResult, Field, FieldKind, MAX_OPTIONS, MAX_PROPERTIES, MAX_SCORE_LEVELS, SchemaError,
    answers_to_json, details, plan_from_json_schema, project_answers, questions_from_json_schema,
    questions_from_pydantic, schema_of,
};
