//! Preset definitions and agent-facing preset behaviour, ported from
//! `laya/presets.py`.
//!
//! The question/state *builders* are already ported in
//! [`rdr_routing::presets`] and are imported, not copied: [`Preset::questions`]
//! is a thin dispatch over them. What remains here is the part `rdr-routing`
//! deliberately did not take — the name registry (`PRESETS` in
//! `laya/mcp/tools.py`) and the deterministic model resolvers
//! (`resolve_openrouter_plan`, `resolve_agy_model`, `resolve_opencode_model`).
//!
//! Every resolver is a pure function of the answers map plus, for OpenRouter,
//! one explicit `prefer_free` flag. No resolver reads the environment: the
//! `OPENROUTER_PREFER_FREE` default is the caller's decision, so a tool result
//! never depends on ambient state.

use rdr_routing::presets as builders;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The preset name registry, aliases included, in the order Python declares
/// it (`PRESETS` in `laya/mcp/tools.py`). Names are the `rdr_preset` tool's
/// accepted values.
pub const PRESET_ALIASES: [(&str, Preset); 12] = [
    ("guard", Preset::Guard),
    ("moderation", Preset::Moderation),
    ("triage", Preset::Triage),
    ("model_router", Preset::ModelRouter),
    ("openroute", Preset::OpenRoute),
    ("openroute_fast", Preset::OpenRouteFast),
    ("open_route", Preset::OpenRoute),
    ("oc_route", Preset::OpenRoute),
    ("openrouter", Preset::OpenRouter),
    ("open_router", Preset::OpenRouter),
    ("agy", Preset::Agy),
    ("agy_route", Preset::Agy),
];

/// A built-in workflow preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Preset {
    Guard,
    Moderation,
    Triage,
    ModelRouter,
    OpenRoute,
    OpenRouteFast,
    OpenRouter,
    Agy,
}

impl Preset {
    /// Canonical name, as used by the Rust tool layer.
    pub const fn name(self) -> &'static str {
        match self {
            Preset::Guard => "guard",
            Preset::Moderation => "moderation",
            Preset::Triage => "triage",
            Preset::ModelRouter => "model_router",
            Preset::OpenRoute => "openroute",
            Preset::OpenRouteFast => "openroute_fast",
            Preset::OpenRouter => "openrouter",
            Preset::Agy => "agy",
        }
    }

    /// Resolve a caller-supplied name, aliases included.
    pub fn from_name(name: &str) -> Option<Self> {
        PRESET_ALIASES
            .iter()
            .find(|(alias, _)| *alias == name)
            .map(|(_, preset)| *preset)
    }

    /// The question map this preset sends through `predict`.
    ///
    /// Built by [`rdr_routing::presets`]; nothing is rebuilt here.
    pub fn questions(self) -> Map<String, Value> {
        match self {
            Preset::Guard => builders::guard_questions(),
            Preset::Moderation => builders::moderation_questions(),
            Preset::Triage => builders::triage_questions(),
            Preset::ModelRouter => builders::router_questions(),
            Preset::OpenRoute => builders::openroute_questions(),
            Preset::OpenRouteFast => builders::openroute_fast_questions(),
            Preset::OpenRouter => builders::openrouter_questions(),
            Preset::Agy => builders::agy_route_questions(),
        }
    }

    /// Every accepted name, sorted the way Python's `sorted(PRESETS)` is, for
    /// the `invalid_preset` message.
    pub fn sorted_names() -> Vec<&'static str> {
        let mut names: Vec<&'static str> = PRESET_ALIASES.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        names
    }
}

/// A `noul` label pair that is not exactly two distinct non-empty strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoulLabelError(pub &'static str);

impl std::fmt::Display for NoulLabelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for NoulLabelError {}

/// `_DEFAULT_NOUL_LABELS`, resolved: `("false", "true")`.
pub const DEFAULT_NOUL_LABELS: (&str, &str) = ("false", "true");

/// `_resolve_noul_labels`: validate a `labels` map and return `(false, true)`.
///
/// The prompt-facing half of `render_options` for `noul` questions. Passing
/// `None` yields the defaults; a map must carry exactly `false` and `true`,
/// mapped to distinct non-empty strings.
pub fn noul_labels(labels: Option<&Value>) -> Result<(String, String), NoulLabelError> {
    const MESSAGE: &str =
        "noul labels must map exactly 'false' and 'true' to distinct non-empty strings";
    let Some(labels) = labels else {
        return Ok((
            DEFAULT_NOUL_LABELS.0.to_string(),
            DEFAULT_NOUL_LABELS.1.to_string(),
        ));
    };
    let Value::Object(map) = labels else {
        return Err(NoulLabelError(MESSAGE));
    };
    let (Some(false_label), Some(true_label)) = (map.get("false"), map.get("true")) else {
        return Err(NoulLabelError(MESSAGE));
    };
    if map.len() != 2 {
        return Err(NoulLabelError(MESSAGE));
    }
    let (Some(false_label), Some(true_label)) = (false_label.as_str(), true_label.as_str()) else {
        return Err(NoulLabelError(MESSAGE));
    };
    if false_label.is_empty() || true_label.is_empty() || false_label == true_label {
        return Err(NoulLabelError(MESSAGE));
    }
    Ok((false_label.to_string(), true_label.to_string()))
}

/// The OpenRouter recommendation, field-for-field with the Python dict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRouterPlan {
    pub recommended_model: String,
    pub is_free: bool,
    pub second_best: Option<String>,
    pub fallback_models: Vec<String>,
    pub model_chain: Vec<String>,
}

/// `resolve_openrouter_plan`: recommended model plus a fallback chain.
///
/// `prefer_free = None` means "the caller did not decide". Python then reads
/// `OPENROUTER_PREFER_FREE`, defaulting to true; here `None` maps to `true` so
/// the default is reproduced without reading the environment.
pub fn resolve_openrouter_plan(answers: &Value, prefer_free: Option<bool>) -> OpenRouterPlan {
    let prefer_free = prefer_free.unwrap_or(true);
    let tier = choice(answers, "model_tier").unwrap_or("standard");
    let task_type = choice(answers, "task_type").unwrap_or("coding");
    let needs_reasoning = answers.get("needs_strong_reasoning").is_some_and(|value| {
        value.get("value") == Some(&Value::Bool(true))
            || matches!(value.get("choice"), Some(Value::String(text)) if text == "true")
            || value.get("choice") == Some(&Value::Bool(true))
    });
    let complexity = answers
        .get("complexity")
        .and_then(|value| value.get("score"));
    let is_very_complex = match complexity {
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value >= 2.5),
        Some(Value::String(text)) => text == "complex" || text == "very_complex",
        _ => false,
    };

    let (primary, fallbacks): (&str, &[&str]) =
        if tier == "reasoning" || task_type == "math_or_logic" || needs_reasoning {
            let primary = if prefer_free {
                "deepseek/deepseek-r1:free"
            } else {
                "deepseek/deepseek-r1"
            };
            (
                primary,
                &[
                    "deepseek/deepseek-r1",
                    "meta-llama/llama-3.3-70b-instruct:free",
                    "openai/o3-mini",
                ],
            )
        } else if (tier == "frontier" || task_type == "architecture" || task_type == "security")
            && is_very_complex
        {
            (
                "anthropic/claude-3.5-sonnet",
                &[
                    "openai/gpt-4o",
                    "deepseek/deepseek-r1",
                    "qwen/qwen-2.5-coder-32b-instruct:free",
                ],
            )
        } else if tier == "budget" || task_type == "simple" || task_type == "documentation" {
            let primary = if prefer_free {
                "meta-llama/llama-3.3-70b-instruct:free"
            } else {
                "deepseek/deepseek-chat"
            };
            (
                primary,
                &[
                    "deepseek/deepseek-chat:free",
                    "deepseek/deepseek-chat",
                    "google/gemini-2.0-flash-exp:free",
                ],
            )
        } else {
            let primary = if prefer_free {
                "qwen/qwen-2.5-coder-32b-instruct:free"
            } else {
                "qwen/qwen-2.5-coder-32b-instruct"
            };
            (
                primary,
                &[
                    "qwen/qwen-2.5-coder-32b-instruct",
                    "meta-llama/llama-3.3-70b-instruct:free",
                    "deepseek/deepseek-chat",
                ],
            )
        };

    let fallbacks: Vec<String> = fallbacks
        .iter()
        .filter(|candidate| **candidate != primary)
        .map(|candidate| (*candidate).to_string())
        .collect();
    let mut chain = vec![primary.to_string()];
    chain.extend(fallbacks.iter().cloned());

    OpenRouterPlan {
        recommended_model: primary.to_string(),
        is_free: primary.contains(":free"),
        second_best: fallbacks.first().cloned(),
        fallback_models: fallbacks,
        model_chain: chain,
    }
}

/// `resolve_openrouter_model`: just the recommended model ID.
pub fn resolve_openrouter_model(answers: &Value, prefer_free: Option<bool>) -> String {
    resolve_openrouter_plan(answers, prefer_free).recommended_model
}

/// The Antigravity recommendation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyPlan {
    pub model: String,
    pub tier: String,
    pub subagent_tier: String,
    pub mode: String,
}

/// `resolve_agy_model`: model, tier and session mode.
pub fn resolve_agy_model(answers: &Value) -> AgyPlan {
    let mut tier = choice(answers, "model_tier").unwrap_or("flash");
    let interaction = choice(answers, "interaction").unwrap_or("task");
    let needs_reasoning = answers
        .get("needs_strong_reasoning")
        .is_some_and(|value| value.get("value") == Some(&Value::Bool(true)));

    let (model, subagent_tier) = if needs_reasoning || tier == "pro" {
        tier = "pro";
        ("gemini-3.1-pro-high", "pro")
    } else if tier == "flash_lite" {
        ("gemini-3.8-flash-low", "flash_lite")
    } else {
        tier = "flash";
        ("gemini-3.8-flash-medium", "flash")
    };

    AgyPlan {
        model: model.to_string(),
        tier: tier.to_string(),
        subagent_tier: subagent_tier.to_string(),
        mode: if interaction == "qa" {
            "print"
        } else {
            "interactive"
        }
        .to_string(),
    }
}

/// The OpenCode recommendation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodePlan {
    pub model: String,
    pub tier: String,
    pub mode: String,
}

/// `resolve_opencode_model`: model, tier and session mode.
pub fn resolve_opencode_model(answers: &Value) -> OpenCodePlan {
    let tier = choice(answers, "model_tier").unwrap_or("flash");
    let interaction = choice(answers, "interaction").unwrap_or("task");
    let model = match tier {
        "pro" => "opencode/gemini-3.1-pro",
        "flash_lite" => "laya/free",
        _ => "opencode/gemini-3.8-flash",
    };
    OpenCodePlan {
        model: model.to_string(),
        tier: tier.to_string(),
        mode: if interaction == "qa" {
            "print"
        } else {
            "interactive"
        }
        .to_string(),
    }
}

/// `answers[qid]["choice"]` with Python's default semantics.
fn choice<'a>(answers: &'a Value, question: &str) -> Option<&'a str> {
    answers
        .get(question)
        .and_then(|answer| answer.get("choice"))
        .and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aliases_resolve_to_canonical_presets() {
        assert_eq!(Preset::from_name("oc_route"), Some(Preset::OpenRoute));
        assert_eq!(Preset::from_name("open_router"), Some(Preset::OpenRouter));
        assert_eq!(Preset::from_name("agy_route"), Some(Preset::Agy));
        assert_eq!(Preset::from_name("nope"), None);
        assert_eq!(Preset::Guard.name(), "guard");
    }

    #[test]
    fn preset_questions_come_from_routing() {
        // Byte-identical to the routing builders, not a copy.
        assert_eq!(Preset::Guard.questions(), builders::guard_questions());
        assert_eq!(
            Preset::ModelRouter.questions(),
            builders::router_questions()
        );
    }

    #[test]
    fn noul_labels_default_and_validate() {
        assert_eq!(
            noul_labels(None).expect("defaults"),
            ("false".to_string(), "true".to_string())
        );
        let custom = json!({ "false": "nao", "true": "sim" });
        assert_eq!(
            noul_labels(Some(&custom)).expect("custom"),
            ("nao".to_string(), "sim".to_string())
        );
        for bad in [
            json!({ "false": "x" }),
            json!({ "false": "x", "true": "x" }),
            json!({ "false": "", "true": "y" }),
            json!({ "false": "x", "true": "y", "maybe": "z" }),
            json!("x"),
        ] {
            assert!(noul_labels(Some(&bad)).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn openrouter_defaults_prefer_free() {
        let answers = json!({});
        let plan = resolve_openrouter_plan(&answers, None);
        assert_eq!(
            plan.recommended_model,
            "qwen/qwen-2.5-coder-32b-instruct:free"
        );
        assert!(plan.is_free);
        assert_eq!(
            plan.second_best.as_deref(),
            Some("qwen/qwen-2.5-coder-32b-instruct")
        );
    }

    #[test]
    fn openrouter_paid_reasoning_drops_the_free_primary_from_fallbacks() {
        let answers = json!({ "model_tier": { "choice": "reasoning" } });
        let plan = resolve_openrouter_plan(&answers, Some(false));
        assert_eq!(plan.recommended_model, "deepseek/deepseek-r1");
        assert!(!plan.is_free);
        assert_eq!(plan.model_chain[0], "deepseek/deepseek-r1");
        assert!(
            !plan
                .fallback_models
                .iter()
                .any(|m| m == "deepseek/deepseek-r1")
        );
    }

    #[test]
    fn agy_upgrades_flash_to_pro_when_reasoning_is_needed() {
        let answers = json!({
            "model_tier": { "choice": "flash" },
            "interaction": { "choice": "qa" },
            "needs_strong_reasoning": { "value": true }
        });
        let plan = resolve_agy_model(&answers);
        assert_eq!(plan.model, "gemini-3.1-pro-high");
        assert_eq!(plan.tier, "pro");
        assert_eq!(plan.subagent_tier, "pro");
        assert_eq!(plan.mode, "print");
    }

    #[test]
    fn opencode_maps_the_three_tiers() {
        for (tier, model) in [
            ("pro", "opencode/gemini-3.1-pro"),
            ("flash_lite", "laya/free"),
            ("flash", "opencode/gemini-3.8-flash"),
            ("weird", "opencode/gemini-3.8-flash"),
        ] {
            let answers = json!({ "model_tier": { "choice": tier } });
            let plan = resolve_opencode_model(&answers);
            assert_eq!(plan.model, model);
            assert_eq!(plan.mode, "interactive");
        }
    }
}
