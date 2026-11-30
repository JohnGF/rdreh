//! The `rdr_*` tool layer, ported from `laya/mcp/tools.py`.
//!
//! These are pure functions over [`Predictor`]: they validate inputs, apply
//! the deterministic routing policy and assemble typed results. Nothing here
//! speaks JSON-RPC, stdio or MCP — [`crate::tools::ToolError`] carries a stable
//! code the transport maps to its own error envelope.
//!
//! What is *not* here: model loading. `tools.py` reaches into `Router` and
//! `Agent` objects; those are `rdr-inference` types and this crate must build
//! without weights, so the boundary is the [`Predictor`] trait.

use std::time::Instant;

use rdr_routing::policy::{PolicyError, RouteDecision, RouteOptions, route};
use rdr_routing::shortlist::{DEFAULT_SHORTLIST_K, Embedder, ShortlistError, shortlist_questions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::presets::{
    PRESET_ALIASES, Preset, resolve_agy_model, resolve_opencode_model, resolve_openrouter_plan,
};

/// The stable error codes the Python tool layer raises.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorCode {
    InvalidQuestions,
    InvalidState,
    InvalidPreset,
    InvalidModel,
    InvalidPrompt,
    InvalidTarget,
    ModelsNotReady,
    InternalError,
    /// No backing service is wired for this tool. Never a placeholder success.
    Unavailable,
}

impl ToolErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            ToolErrorCode::InvalidQuestions => "invalid_questions",
            ToolErrorCode::InvalidState => "invalid_state",
            ToolErrorCode::InvalidPreset => "invalid_preset",
            ToolErrorCode::InvalidModel => "invalid_model",
            ToolErrorCode::InvalidPrompt => "invalid_prompt",
            ToolErrorCode::InvalidTarget => "invalid_target",
            ToolErrorCode::ModelsNotReady => "models_not_ready",
            ToolErrorCode::InternalError => "internal_error",
            ToolErrorCode::Unavailable => "unavailable",
        }
    }
}

impl std::fmt::Display for ToolErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A user-facing tool failure. The message is safe to return to a model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    pub code: ToolErrorCode,
    pub message: String,
}

impl ToolError {
    pub fn new(code: ToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Unavailable, message)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ToolError {}

/// `VALID_MODELS`, plus the checkpoint a caller may name directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    Auto,
    English,
    Multilingual,
    TypedDecisions,
}

impl Model {
    pub const fn as_str(self) -> &'static str {
        match self {
            Model::Auto => "auto",
            Model::English => "english",
            Model::Multilingual => "multilingual",
            Model::TypedDecisions => "typed-decisions",
        }
    }

    /// `validate_model`: `None` means `auto`; anything else must be one of the
    /// four names.
    pub fn parse(value: Option<&Value>) -> Result<Self, ToolError> {
        let Some(value) = value else {
            return Ok(Model::Auto);
        };
        let Some(name) = value.as_str() else {
            return Err(invalid_model(value));
        };
        match name {
            "auto" => Ok(Model::Auto),
            "english" => Ok(Model::English),
            "multilingual" => Ok(Model::Multilingual),
            "typed-decisions" => Ok(Model::TypedDecisions),
            _ => Err(invalid_model(value)),
        }
    }
}

/// `validate_model`: `None` means `auto`; anything else must be one of the four
/// names.
pub fn validate_model(model: Option<&Value>) -> Result<Model, ToolError> {
    Model::parse(model)
}

fn invalid_model(value: &Value) -> ToolError {
    ToolError::new(
        ToolErrorCode::InvalidModel,
        format!(
            "model must be one of ['auto', 'english', 'multilingual', 'typed-decisions'], got {}",
            py_repr(value)
        ),
    )
}

/// `validate_preset`: resolve a preset name, aliases included.
pub fn validate_preset(preset: &Value) -> Result<Preset, ToolError> {
    if let Some(name) = preset.as_str() {
        if let Some(preset) = Preset::from_name(name) {
            return Ok(preset);
        }
    }
    Err(ToolError::new(
        ToolErrorCode::InvalidPreset,
        format!(
            "preset must be one of {}, got {}",
            py_repr_list(&Preset::sorted_names()),
            py_repr(preset)
        ),
    ))
}

/// `validate_questions`: non-empty object; each entry is normalised to only the
/// keys the checkpoint understands (`type`, `instructions`, `criteria`,
/// `labels`), with `criteria` shape-checked per question type.
pub fn validate_questions(questions: &Value) -> Result<Map<String, Value>, ToolError> {
    let Some(questions) = questions.as_object() else {
        return Err(ToolError::new(
            ToolErrorCode::InvalidQuestions,
            "questions must be a non-empty JSON object keyed by question name, e.g. {\"tier\": {\"type\": \"choice\", \"instructions\": \"Pick a tier\", \"criteria\": {\"flash\": \"simple\", \"pro\": \"complex\"}}}",
        ));
    };
    if questions.is_empty() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidQuestions,
            "questions must be a non-empty JSON object keyed by question name, e.g. {\"tier\": {\"type\": \"choice\", \"instructions\": \"Pick a tier\", \"criteria\": {\"flash\": \"simple\", \"pro\": \"complex\"}}}",
        ));
    }

    let mut cleaned = Map::with_capacity(questions.len());
    for (name, spec) in questions {
        if name.is_empty() {
            return Err(ToolError::new(
                ToolErrorCode::InvalidQuestions,
                "questions keys must be non-empty strings",
            ));
        }
        let Some(spec) = spec.as_object() else {
            return Err(ToolError::new(
                ToolErrorCode::InvalidQuestions,
                format!("questions[{name}] must be an object with type, instructions and criteria (e.g. {{\"type\": \"choice\", \"instructions\": \"...\", \"criteria\": {{\"a\": \"...\"}}}})"),
            ));
        };
        let qtype = spec.get("type").and_then(Value::as_str).ok_or_else(|| {
            ToolError::new(
                ToolErrorCode::InvalidQuestions,
                format!(
                    "questions[{name}].type must be one of ['choice', 'noul', 'score'], got {}",
                    py_repr(spec.get("type").unwrap_or(&Value::Null))
                ),
            )
        })?;
        let instructions = spec
            .get("instructions")
            .and_then(Value::as_str)
            .filter(|instructions| !instructions.trim().is_empty())
            .ok_or_else(|| {
                ToolError::new(
                    ToolErrorCode::InvalidQuestions,
                    format!("questions[{name}].instructions must be a non-empty string"),
                )
            })?;

        let mut entry = Map::new();
        entry.insert("type".to_string(), Value::String(qtype.to_string()));
        entry.insert(
            "instructions".to_string(),
            Value::String(instructions.to_string()),
        );

        let criteria = spec.get("criteria");
        match qtype {
            "choice" => {
                let Some(criteria) = criteria.and_then(Value::as_object) else {
                    return Err(ToolError::new(
                        ToolErrorCode::InvalidQuestions,
                        format!(
                            "questions[{name}].criteria must be a non-empty object of label -> description"
                        ),
                    ));
                };
                if criteria.is_empty() {
                    return Err(ToolError::new(
                        ToolErrorCode::InvalidQuestions,
                        format!(
                            "questions[{name}].criteria must be a non-empty object of label -> description"
                        ),
                    ));
                }
                entry.insert("criteria".to_string(), Value::Object(criteria.clone()));
            }
            "score" => {
                let empty = criteria
                    .and_then(Value::as_array)
                    .is_none_or(|levels| levels.is_empty());
                if empty {
                    return Err(ToolError::new(
                        ToolErrorCode::InvalidQuestions,
                        format!(
                            "questions[{name}].criteria must be a non-empty list of rubric levels"
                        ),
                    ));
                }
                entry.insert(
                    "criteria".to_string(),
                    criteria.cloned().unwrap_or(Value::Null),
                );
            }
            "noul" => {
                if let Some(criteria) = criteria.filter(|criteria| !criteria.is_null()) {
                    if !criteria.is_object() {
                        return Err(ToolError::new(
                            ToolErrorCode::InvalidQuestions,
                            format!(
                                "questions[{name}].criteria must be an object when present (noul)"
                            ),
                        ));
                    }
                    entry.insert("criteria".to_string(), criteria.clone());
                }
                if let Some(labels) = spec.get("labels") {
                    entry.insert("labels".to_string(), labels.clone());
                }
            }
            other => {
                return Err(ToolError::new(
                    ToolErrorCode::InvalidQuestions,
                    format!(
                        "questions[{name}].type must be one of 'choice', 'score', 'noul', got {}",
                        py_repr(&Value::String(other.to_string()))
                    ),
                ));
            }
        }
        cleaned.insert(name.clone(), Value::Object(entry));
    }
    Ok(cleaned)
}

/// `validate_state`: a non-empty JSON object, copied.
pub fn validate_state(state: &Value) -> Result<Map<String, Value>, ToolError> {
    match state.as_object() {
        Some(state) if !state.is_empty() => Ok(state.clone()),
        _ => Err(ToolError::new(
            ToolErrorCode::InvalidState,
            "state must be a non-empty JSON object",
        )),
    }
}

/// One forward pass at one checkpoint.
///
/// Implemented by `rdr-inference` (or an app wrapper around it). Returning an
/// error is the only honest answer when no checkpoint is loaded: the tool layer
/// never invents answers.
pub trait Predictor {
    /// `predict`/`system_one`: the payload must carry an `answers` object.
    fn predict(
        &self,
        checkpoint: &str,
        state: &Value,
        questions: &Map<String, Value>,
    ) -> Result<Value, ToolError>;

    /// The device the checkpoint actually runs on, when it can be read.
    /// `None` is "unknown", never a guess.
    fn device(&self, _checkpoint: &str) -> Option<String> {
        None
    }
}

/// The routing block every tool result carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingSummary {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl RoutingSummary {
    /// A routing decision carries no repository in Rust: `policy::route`
    /// chooses a checkpoint, not a repo.
    pub fn from_decision(decision: &RouteDecision) -> Self {
        Self {
            model: decision.model.clone(),
            repo: None,
            reason: Some(decision.reason.clone()),
        }
    }

    /// `{"model": ..., "repo": None, "reason": "explicit model"}`.
    pub fn explicit(model: &str) -> Self {
        Self {
            model: model.to_string(),
            repo: None,
            reason: Some("explicit model".to_string()),
        }
    }
}

/// `rdr_predict`'s result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PredictResult {
    pub answers: Map<String, Value>,
    pub routing: RoutingSummary,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// `rdr_predict`: typed questions, one forward pass.
pub fn rdr_predict(
    predictor: &dyn Predictor,
    state: &Value,
    questions: &Value,
    model: Option<&Value>,
    opts: &RouteOptions,
) -> Result<PredictResult, ToolError> {
    let state = validate_state(state)?;
    let questions = validate_questions(questions)?;
    let model = Model::parse(model)?;
    let state = Value::Object(state);

    let (checkpoint, routing) = match model {
        Model::Auto => {
            let decision = route(&state, &questions, opts).map_err(policy_error)?;
            let routing = RoutingSummary::from_decision(&decision);
            (decision.model, routing)
        }
        explicit => {
            let name = explicit.as_str();
            (name.to_string(), RoutingSummary::explicit(name))
        }
    };

    let started = Instant::now();
    let payload = predictor.predict(&checkpoint, &state, &questions)?;
    let latency_ms = round3(started.elapsed().as_secs_f64() * 1000.0);

    let answers = payload
        .get("answers")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| {
            ToolError::new(
                ToolErrorCode::InternalError,
                "predict returned non-object answers",
            )
        })?;

    Ok(PredictResult {
        answers,
        routing,
        latency_ms,
        device: predictor
            .device(&checkpoint)
            .filter(|device| !device.is_empty()),
    })
}

/// `rdr_route`'s result: the decision, no forward pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteResult {
    pub routing: RoutingSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<String>,
}

/// `rdr_route`: routing decision only.
pub fn rdr_route(
    state: &Value,
    questions: &Value,
    opts: &RouteOptions,
) -> Result<RouteResult, ToolError> {
    let state = validate_state(state)?;
    let questions = validate_questions(questions)?;
    let decision = route(&Value::Object(state), &questions, opts).map_err(policy_error)?;
    Ok(RouteResult {
        routing: RoutingSummary::from_decision(&decision),
        confidence: decision.confidence.map(|value| format!("{value}")),
    })
}

/// `rdr_shortlist`'s result: the model payload plus the embedding shortlist.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShortlistToolResult {
    pub answers: Map<String, Value>,
    pub routing: RoutingSummary,
    /// `shortlist`: per-question `labels`/`scores`/`n`/`k`/`passthrough`.
    pub shortlist: Map<String, Value>,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

/// `rdr_shortlist`: shortlist each choice question, then one forward pass.
///
/// The ranking is [`rdr_routing::shortlist::shortlist_questions`]; this
/// function only validates, routes and assembles the tool result.
pub fn rdr_shortlist(
    predictor: &dyn Predictor,
    embedder: &dyn Embedder,
    state: &Value,
    questions: &Value,
    model: Option<&Value>,
    k: Option<usize>,
    opts: &RouteOptions,
) -> Result<ShortlistToolResult, ToolError> {
    let state = validate_state(state)?;
    let questions = validate_questions(questions)?;
    let model = Model::parse(model)?;
    let k = k.unwrap_or(DEFAULT_SHORTLIST_K);
    let state = Value::Object(state);

    let (checkpoint, routing) = match model {
        Model::Auto => {
            let decision = route(&state, &questions, opts).map_err(policy_error)?;
            let routing = RoutingSummary::from_decision(&decision);
            (decision.model, routing)
        }
        explicit => {
            let name = explicit.as_str();
            (name.to_string(), RoutingSummary::explicit(name))
        }
    };

    let started = Instant::now();
    let reduced = shortlist_questions(&state, &questions, embedder, k).map_err(shortlist_error)?;
    let payload = predictor.predict(&checkpoint, &state, &reduced.questions)?;
    let latency_ms = round3(started.elapsed().as_secs_f64() * 1000.0);

    let answers = payload
        .get("answers")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| {
            ToolError::new(
                ToolErrorCode::InternalError,
                "predict returned non-object answers",
            )
        })?;

    Ok(ShortlistToolResult {
        answers,
        routing,
        shortlist: reduced.meta,
        latency_ms,
        device: predictor
            .device(&checkpoint)
            .filter(|device| !device.is_empty()),
    })
}

/// `rdr_preset`'s result: the model payload plus the preset's recommendation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PresetResult {
    pub preset: String,
    pub answers: Map<String, Value>,
    pub routing: RoutingSummary,
    pub latency_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended_mode: Option<String>,
    /// Antigravity's subagent tier, reported as `subagent_model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_free: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub second_best: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_chain: Option<Vec<String>>,
    pub target: String,
}

/// Which downstream agent a preset recommendation addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresetTarget {
    OpenRouter,
    Agy,
    OpenCode,
    Claude,
}

impl PresetTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            PresetTarget::OpenRouter => "openrouter",
            PresetTarget::Agy => "agy",
            PresetTarget::OpenCode => "opencode",
            PresetTarget::Claude => "claude",
        }
    }
}

/// `rdr_preset`: run a built-in workflow preset and resolve its recommendation.
///
/// The preset always predicts with `model = "auto"`, as Python does, and reads
/// `prefer_free` from the state so the OpenRouter default travels with the call.
pub fn rdr_preset(
    predictor: &dyn Predictor,
    preset: &Value,
    state: &Value,
    opts: &RouteOptions,
) -> Result<PresetResult, ToolError> {
    let preset = validate_preset(preset)?;
    let questions = Value::Object(preset.questions());

    // Python reads `prefer_free` from the validated state; keep it there.
    let prefer_free = validate_state(state)
        .ok()
        .and_then(|state| state.get("prefer_free").and_then(Value::as_bool));

    let result = rdr_predict(predictor, state, &questions, None, opts)?;
    let answers = Value::Object(result.answers.clone());

    let mut out = PresetResult {
        preset: preset.name().to_string(),
        answers: result.answers,
        routing: result.routing,
        latency_ms: result.latency_ms,
        device: result.device,
        recommended_model: None,
        recommended_tier: None,
        recommended_mode: None,
        subagent_model: None,
        is_free: None,
        second_best: None,
        fallback_models: None,
        model_chain: None,
        target: PresetTarget::OpenRouter.as_str().to_string(),
    };

    match preset {
        Preset::OpenRouter => {
            let plan = resolve_openrouter_plan(&answers, prefer_free);
            out.recommended_model = Some(plan.recommended_model);
            out.is_free = Some(plan.is_free);
            out.second_best = plan.second_best;
            out.fallback_models = Some(plan.fallback_models);
            out.model_chain = Some(plan.model_chain);
            out.target = PresetTarget::OpenRouter.as_str().to_string();
        }
        Preset::Agy => {
            let plan = resolve_agy_model(&answers);
            out.recommended_model = Some(plan.model);
            out.recommended_tier = Some(plan.tier);
            out.subagent_model = Some(plan.subagent_tier);
            out.recommended_mode = Some(plan.mode);
            out.target = PresetTarget::Agy.as_str().to_string();
        }
        Preset::OpenRoute => {
            let plan = resolve_opencode_model(&answers);
            out.recommended_model = Some(plan.model);
            out.recommended_tier = Some(plan.tier);
            out.recommended_mode = Some(plan.mode);
            out.target = PresetTarget::OpenCode.as_str().to_string();
        }
        // `guard`, `moderation`, `triage`, `model_router` and `openroute_fast`
        // answer their own questions; none maps onto an agent session.
        _ => {}
    }
    Ok(out)
}

/// `_detect_platform`: an explicit target wins, then Antigravity's environment,
/// then OpenRouter. Both inputs are parameters so the default is testable and
/// no tool result silently depends on ambient state.
pub fn detect_platform(env_target: Option<&str>, antigravity: bool) -> &'static str {
    match env_target.map(str::trim).filter(|value| !value.is_empty()) {
        Some("agy") => "agy",
        Some("opencode") => "opencode",
        Some("openrouter") => "openrouter",
        Some("claude") => "claude",
        Some(_) => "openrouter",
        None if antigravity => "agy",
        None => "openrouter",
    }
}

/// `rdr_dispatch`: classify a prompt and resolve the optimal model for a target
/// platform (`openrouter` / `agy` / `opencode` / `claude`).
pub fn rdr_dispatch(
    predictor: &dyn Predictor,
    prompt: &str,
    target: &str,
    prefer_free: Option<bool>,
    opts: &RouteOptions,
) -> Result<PresetResult, ToolError> {
    if prompt.trim().is_empty() {
        return Err(ToolError::new(
            ToolErrorCode::InvalidPrompt,
            "prompt must be a non-empty string",
        ));
    }
    let target = target.trim().to_lowercase();
    let target = if matches!(target.as_str(), "auto" | "default" | "current" | "") {
        "openrouter"
    } else {
        target.as_str()
    };
    if !matches!(target, "openrouter" | "agy" | "opencode" | "claude") {
        return Err(ToolError::new(
            ToolErrorCode::InvalidTarget,
            format!(
                "target must be one of ['agy', 'claude', 'opencode', 'openrouter'], got {}",
                py_repr(&Value::String(target.to_string()))
            ),
        ));
    }

    let mut state = Map::new();
    state.insert(
        "prompt".to_string(),
        Value::String(prompt.trim().to_string()),
    );
    if let Some(prefer_free) = prefer_free {
        state.insert("prefer_free".to_string(), Value::Bool(prefer_free));
    }
    let state = Value::Object(state);

    let preset = match target {
        "openrouter" => "openrouter",
        "agy" => "agy_route",
        "opencode" => "openroute",
        _ => "openroute_fast",
    };
    let mut result = rdr_preset(predictor, &Value::String(preset.to_string()), &state, opts)?;

    if target == "claude" {
        // Python hard-codes the Claude mapping: the `openroute_fast` answers
        // carry the tier, and only `flash_lite` maps to Haiku.
        let tier = result
            .answers
            .get("model_tier")
            .and_then(|answer| answer.get("choice"))
            .and_then(Value::as_str)
            .unwrap_or("flash");
        result.recommended_model = Some(
            if tier == "flash_lite" {
                "claude-3-5-haiku-20241022"
            } else {
                "claude-3-5-sonnet-20241022"
            }
            .to_string(),
        );
        result.target = PresetTarget::Claude.as_str().to_string();
    }
    Ok(result)
}

fn policy_error(error: PolicyError) -> ToolError {
    match error {
        PolicyError::UnknownModel(name) => {
            ToolError::new(ToolErrorCode::InvalidModel, format!("unknown model {name}"))
        }
    }
}

fn shortlist_error(error: ShortlistError) -> ToolError {
    ToolError::new(ToolErrorCode::InvalidQuestions, error.to_string())
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// `repr()` for the JSON values that reach an error message.
fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        other => other.to_string(),
    }
}

/// `repr()` for a list of strings: `['a', 'b']`.
fn py_repr_list(items: &[&str]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|item| py_repr(&Value::String((*item).to_string())))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Every preset name, for a transport that advertises them.
pub fn preset_names() -> Vec<&'static str> {
    PRESET_ALIASES.iter().map(|(name, _)| *name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Stub {
        answers: Value,
        seen: std::sync::Mutex<Vec<String>>,
    }

    impl Stub {
        fn new(answers: Value) -> Self {
            Self {
                answers,
                seen: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl Predictor for Stub {
        fn predict(
            &self,
            checkpoint: &str,
            _state: &Value,
            _questions: &Map<String, Value>,
        ) -> Result<Value, ToolError> {
            self.seen.lock().expect("lock").push(checkpoint.to_string());
            Ok(json!({ "answers": self.answers }))
        }

        fn device(&self, _checkpoint: &str) -> Option<String> {
            Some("cpu".to_string())
        }
    }

    struct Broken;

    impl Predictor for Broken {
        fn predict(
            &self,
            _checkpoint: &str,
            _state: &Value,
            _questions: &Map<String, Value>,
        ) -> Result<Value, ToolError> {
            Err(ToolError::new(
                ToolErrorCode::ModelsNotReady,
                "no checkpoint loaded",
            ))
        }
    }

    #[test]
    fn state_must_be_a_non_empty_object() {
        assert!(validate_state(&json!({})).is_err());
        assert!(validate_state(&json!("text")).is_err());
        assert_eq!(
            validate_state(&json!({ "body": "hi" })).expect("state"),
            json!({ "body": "hi" }).as_object().expect("object").clone()
        );
    }

    #[test]
    fn questions_are_normalised_and_checked() {
        let questions = json!({
            "intent": {
                "type": "choice",
                "instructions": "pick one",
                "criteria": { "a": "first", "b": "second" },
                "extra": "dropped"
            },
            "urgent": { "type": "noul", "instructions": "is it urgent?" }
        });
        let cleaned = validate_questions(&questions).expect("valid");
        let intent = cleaned
            .get("intent")
            .expect("intent")
            .as_object()
            .expect("obj");
        assert!(!intent.contains_key("extra"));
        assert_eq!(intent.get("instructions"), Some(&json!("pick one")));

        for bad in [
            json!({}),
            json!({ "q": { "type": "choice", "instructions": "x" } }),
            json!({ "q": { "type": "choice", "instructions": "x", "criteria": {} } }),
            json!({ "q": { "type": "score", "instructions": "x", "criteria": [] } }),
            json!({ "q": { "type": "bogus", "instructions": "x" } }),
            json!({ "q": "not an object" }),
        ] {
            let error = validate_questions(&bad).expect_err("must reject");
            assert_eq!(error.code, ToolErrorCode::InvalidQuestions);
        }
    }

    #[test]
    fn preset_aliases_validate_and_unknown_names_list_the_registry() {
        assert_eq!(
            validate_preset(&json!("oc_route")).expect("alias"),
            Preset::OpenRoute
        );
        let error = validate_preset(&json!("nope")).expect_err("reject");
        assert_eq!(error.code, ToolErrorCode::InvalidPreset);
        assert!(
            error
                .message
                .starts_with("preset must be one of ['agy', 'agy_route'")
        );
    }

    #[test]
    fn model_parsing_matches_the_python_set() {
        assert_eq!(Model::parse(None).expect("none"), Model::Auto);
        assert_eq!(
            Model::parse(Some(&json!("typed-decisions"))).expect("typed"),
            Model::TypedDecisions
        );
        assert_eq!(
            Model::parse(Some(&json!("gpt"))).expect_err("reject").code,
            ToolErrorCode::InvalidModel
        );
    }

    #[test]
    fn predict_auto_routes_then_calls_the_routed_checkpoint() {
        let stub = Stub::new(json!({ "intent": { "choice": "billing" } }));
        let result = rdr_predict(
            &stub,
            &json!({ "subject": "Invoice", "body": "Where is it?" }),
            &json!({ "intent": { "type": "choice", "instructions": "pick", "criteria": { "billing": "money", "tech": "bug" } } }),
            None,
            &RouteOptions::default(),
        )
        .expect("predict");
        let seen = stub.seen.lock().expect("lock").clone();
        assert_eq!(seen, ["english"]);
        assert_eq!(result.routing.model, "english");
        assert_eq!(result.routing.repo, None);
        assert_eq!(result.device.as_deref(), Some("cpu"));
        assert!(result.answers.contains_key("intent"));
    }

    #[test]
    fn predict_reports_a_missing_checkpoint_instead_of_inventing_answers() {
        let error = rdr_predict(
            &Broken,
            &json!({ "body": "hi" }),
            &json!({ "urgent": { "type": "noul", "instructions": "urgent?" } }),
            Some(&json!("english")),
            &RouteOptions::default(),
        )
        .expect_err("must fail");
        assert_eq!(error.code, ToolErrorCode::ModelsNotReady);
    }

    #[test]
    fn route_never_calls_the_predictor() {
        let result = rdr_route(
            &json!({ "body": "hello" }),
            &json!({ "intent": { "type": "choice", "instructions": "pick", "criteria": { "a": "x" } } }),
            &RouteOptions {
                model: Some("multilingual".to_string()),
                ..RouteOptions::default()
            },
        )
        .expect("route");
        assert_eq!(result.routing.model, "multilingual");
        assert_eq!(
            result.routing.reason.as_deref(),
            Some("explicit model='multilingual'")
        );
    }

    #[test]
    fn shortlist_returns_meta_and_model_answers() {
        struct Exact;

        impl Embedder for Exact {
            fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f64>>, ShortlistError> {
                Ok(texts
                    .iter()
                    .map(|text| vec![text.len() as f64, 1.0])
                    .collect())
            }
        }

        let stub = Stub::new(json!({ "intent": { "choice": "billing" } }));
        let result = rdr_shortlist(
            &stub,
            &Exact,
            &json!({ "body": "invoice" }),
            &json!({ "intent": { "type": "choice", "instructions": "pick", "criteria": { "billing": "money", "tech": "bug" } } }),
            Some(&json!("english")),
            Some(1),
            &RouteOptions::default(),
        )
        .expect("shortlist");
        assert_eq!(result.shortlist.get("intent").expect("meta")["k"], json!(1));
        assert!(result.answers.contains_key("intent"));
    }

    #[test]
    fn preset_resolution_targets_the_right_agent() {
        let stub = Stub::new(json!({
            "model_tier": { "choice": "pro" },
            "interaction": { "choice": "qa" }
        }));
        let result = rdr_preset(
            &stub,
            &json!("agy_route"),
            &json!({ "body": "fix it" }),
            &RouteOptions::default(),
        )
        .expect("preset");
        assert_eq!(result.preset, "agy");
        assert_eq!(result.target, "agy");
        assert_eq!(
            result.recommended_model.as_deref(),
            Some("gemini-3.1-pro-high")
        );
        assert_eq!(result.recommended_mode.as_deref(), Some("print"));
    }

    #[test]
    fn dispatch_rejects_an_unknown_target() {
        let stub = Stub::new(json!({}));
        let error = rdr_dispatch(&stub, "do it", "bedrock", None, &RouteOptions::default())
            .expect_err("reject");
        assert_eq!(error.code, ToolErrorCode::InvalidTarget);
    }
}
