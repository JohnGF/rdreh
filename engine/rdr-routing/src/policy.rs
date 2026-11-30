//! Checkpoint selection policy: alias resolution, typed-decision workflow matching, language
//! hint precedence and the resulting [`RouteDecision`].
//!
//! Mirrors `laya/router.py`. Script and language detection is delegated to [`crate::lang`].

use std::fmt;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::lang::take_chars;

// Compatibility re-exports: these items were public on `core::policy` before the split, and
// `src/bin/**` still reaches `analyse` through that path.
pub use crate::lang::{
    analyse, is_english, Detection, ENGLISH_RESCUE_DIACRITIC_RATE, NON_EN_DIACRITIC_RATE,
    NON_LATIN_FRACTION, NON_LATIN_MIN_FRACTION, NON_LATIN_MIN_LETTERS,
};

/// Checkpoint for English Latin text.
pub const ENGLISH: &str = "english";
/// Checkpoint for non-Latin scripts and non-English Latin text.
pub const MULTILINGUAL: &str = "multilingual";
/// Checkpoint for the typed-decision question workflows.
pub const TYPED_DECISIONS: &str = "typed-decisions";

/// Every checkpoint name, in the order the Python reference defines them.
pub const CHECKPOINTS: [&str; 3] = [ENGLISH, MULTILINGUAL, TYPED_DECISIONS];
const LANGUAGE_AGNOSTIC_CODES: &[&str] = &["c", "posix", "und", "zxx", "mul"];
const ENGLISH_SUBTAGS: &[&str] = &["en", "eng", "english"];

/// Aliases accepted by [`normalise_name`], as in `router._ALIASES`.
const ALIASES: &[(&str, &str)] = &[
    ("en", ENGLISH),
    ("laya", ENGLISH),
    ("default", ENGLISH),
    ("multi", MULTILINGUAL),
    ("ml", MULTILINGUAL),
    ("rdr-multilingual", MULTILINGUAL),
    ("typed", TYPED_DECISIONS),
    ("typed_decisions", TYPED_DECISIONS),
    ("rdr-typed-decisions", TYPED_DECISIONS),
    ("decisions", TYPED_DECISIONS),
];

/// Question-id signatures of the four typed-decisions workflows (`router._TYPED_DECISION_WORKFLOWS`).
const TYPED_DECISION_WORKFLOWS: &[(&str, &[&str])] = &[
    (
        "agent_trace_observability",
        &["action", "needs_review", "outcome", "risk", "urgency"],
    ),
    (
        "customer_service",
        &["action", "category", "churn_risk", "needs_human", "urgency"],
    ),
    (
        "invoice_processing",
        &[
            "discrepancy_severity",
            "disposition",
            "duplicate",
            "matches_order",
            "urgency",
        ],
    ),
    (
        "security_incidents",
        &[
            "credential_compromise",
            "disposition",
            "severity",
            "true_positive",
            "urgency",
        ],
    ),
];

/// The routing outcome: which checkpoint, and why.
///
/// `confidence` is the slot the Python API reserves for a calibrated routing confidence. The
/// policy has no calibrated number to report, so it stays `None` rather than inventing one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RouteDecision {
    pub model: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

impl RouteDecision {
    fn new(model: &str, reason: String) -> Self {
        Self {
            model: model.to_string(),
            reason,
            confidence: None,
        }
    }
}

/// Per-request routing overrides, mirroring `Router.route`'s keyword arguments.
///
/// `lang_guess` is the per-call hint; `router_lang_guess` stands in for the hint installed on a
/// Python `Router(lang_guess=...)`. Callable hints cannot be ported and are not accepted: a
/// hint is a language code, and a hint that resolves to nothing falls through to detection.
#[derive(Debug, Clone, Default)]
pub struct RouteOptions {
    pub model: Option<String>,
    pub task: Option<String>,
    pub lang: Option<String>,
    pub lang_guess: Option<String>,
    pub router_lang_guess: Option<String>,
    /// Opt-in equivalent of `Router(auto_task_detection=True)`. When false (the Python default)
    /// a typed-decision question shape never selects `typed-decisions` on its own.
    pub auto_task_detection: bool,
}

/// A routing request that cannot be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    UnknownModel(String),
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PolicyError::UnknownModel(name) => {
                let mut models: Vec<&str> = CHECKPOINTS.to_vec();
                models.sort_unstable();
                let mut aliases: Vec<&str> = ALIASES.iter().map(|(alias, _)| *alias).collect();
                aliases.sort_unstable();
                write!(
                    f,
                    "unknown model {}; choose one of {} (or an alias: {})",
                    py_repr(name),
                    py_repr_list(&models),
                    py_repr_list(&aliases)
                )
            }
        }
    }
}

impl std::error::Error for PolicyError {}

// --------------------------------------------------------------------------- public API

/// Normalise a model name or alias to one of [`CHECKPOINTS`].
pub fn normalise_name(name: &str) -> Result<&'static str, PolicyError> {
    let key = name.trim().to_lowercase();
    let key = ALIASES
        .iter()
        .find(|(alias, _)| *alias == key)
        .map(|(_, target)| *target)
        .unwrap_or(key.as_str());
    match key {
        ENGLISH => Ok(ENGLISH),
        MULTILINGUAL => Ok(MULTILINGUAL),
        TYPED_DECISIONS => Ok(TYPED_DECISIONS),
        _ => Err(PolicyError::UnknownModel(name.to_string())),
    }
}

/// Name of the typed-decisions workflow whose question ids these are, else `None`.
///
/// Requires an exact id-set match, so an unrelated schema that happens to contain `urgency` is
/// never captured.
pub fn match_typed_decisions_workflow(questions: &Map<String, Value>) -> Option<&'static str> {
    TYPED_DECISION_WORKFLOWS
        .iter()
        .find(|(_, signature)| {
            questions.len() == signature.len()
                && questions
                    .keys()
                    .all(|key| signature.contains(&key.as_str()))
        })
        .map(|(workflow, _)| *workflow)
}

/// Order-sensitive signature of a question schema, for sharing forward passes.
///
/// This is a canonical signature (`a == b` iff the schemas serialize identically), matching the
/// role `router._question_schema` has. Two cosmetic differences remain with Python's
/// `json.dumps(sort_keys=False)`: separators are compact rather than `", "` / `": "`, and key
/// order follows this crate's JSON map, which is sorted unless `serde_json/preserve_order` is
/// enabled. Routing never depends on the signature, only on the id set above.
pub fn question_schema(questions: &Map<String, Value>) -> String {
    serde_json::to_string(questions).unwrap_or_default()
}

/// `Some(true)` for an English language code, `Some(false)` for a non-English one, `None` when
/// the code names no language (blank, `und`, `zxx`, `mul`, `c`, `posix`).
pub fn english_from_code(value: &str) -> Option<bool> {
    let code = value.trim().to_lowercase();
    if code.is_empty() {
        return None;
    }
    let code = code.split('.').next().unwrap_or(""); // en_US.UTF-8 -> en_US
    let primary = code.replace('_', "-");
    let primary = primary.split('-').next().unwrap_or(""); // en_US -> en
    if primary.is_empty() || LANGUAGE_AGNOSTIC_CODES.contains(&primary) {
        return None;
    }
    Some(ENGLISH_SUBTAGS.contains(&primary))
}

/// Decide which checkpoint should serve this request, mirroring `Router.route`.
///
/// Precedence: explicit `model` > explicit `task` > detected workflow (opt-in) > explicit `lang`
/// > `lang_guess` > detected script/language > English.
pub fn route(
    state: &Value,
    questions: &Map<String, Value>,
    opts: &RouteOptions,
) -> Result<RouteDecision, PolicyError> {
    if let Some(model) = opts.model.as_deref() {
        let key = normalise_name(model)?;
        return Ok(RouteDecision::new(
            key,
            format!("explicit model={}", py_repr(model)),
        ));
    }

    if let Some(task) = opts.task.as_deref() {
        let lowered = task.to_lowercase().replace('-', "_");
        let key = if lowered == "typed_decisions" {
            TYPED_DECISIONS
        } else {
            normalise_name(task)?
        };
        return Ok(RouteDecision::new(
            key,
            format!("explicit task={}", py_repr(task)),
        ));
    }

    if let Some(workflow) = match_typed_decisions_workflow(questions) {
        if opts.auto_task_detection {
            return Ok(RouteDecision::new(
                TYPED_DECISIONS,
                format!(
                    "question ids match the {} typed-decisions workflow",
                    py_repr(workflow)
                ),
            ));
        }
    }

    if let Some(lang) = opts.lang.as_deref() {
        if let Some(resolved) = english_from_code(lang) {
            let key = if resolved { ENGLISH } else { MULTILINGUAL };
            return Ok(RouteDecision::new(
                key,
                format!("explicit lang={}", py_repr(lang)),
            ));
        }
    }

    for (source, hint) in [
        ("lang_guess", opts.lang_guess.as_deref()),
        ("Router(lang_guess=...)", opts.router_lang_guess.as_deref()),
    ] {
        if let Some(hint) = hint {
            if let Some(resolved) = english_from_code(hint) {
                let key = if resolved { ENGLISH } else { MULTILINGUAL };
                let identified = if resolved { "English" } else { "non-English" };
                return Ok(RouteDecision::new(
                    key,
                    format!("{source}: the caller identified this as {identified} text"),
                ));
            }
        }
    }

    let det = analyse(state);
    let reason;

    let key = if det.script == "unknown" {
        reason = format!("no letters detected in state; using default ({ENGLISH})");
        ENGLISH
    } else if det.script != "latin" {
        reason = format!(
            "non-Latin script ({}, {:.0}% of letters); the English checkpoint cannot read it",
            det.script,
            100.0 * det.non_latin_fraction
        );
        MULTILINGUAL
    } else if !det.is_english {
        if let Some(mixed) = det.mixed_segment.as_deref() {
            let language = det.language.as_deref().unwrap_or("");
            reason = format!(
                "Latin script, mostly English, but a line or field reads as {} ({}); \
                 the English checkpoint cannot read it",
                py_repr(language),
                py_repr(take_chars(mixed, 60))
            );
        } else if let Some(language) = det.language.as_deref() {
            reason = format!(
                "Latin script but language looks like {}, not English",
                py_repr(language)
            );
        } else {
            reason = format!(
                "Latin script, language not identified but {:.0}% non-English letters; \
                 not safe for the English checkpoint",
                100.0 * det.diacritic_rate
            );
        }
        MULTILINGUAL
    } else if det.language_undecided {
        reason = format!(
            "Latin script, language not identified and no non-English letters; \
             using default ({ENGLISH})"
        );
        ENGLISH
    } else {
        reason = "English Latin text".to_string();
        ENGLISH
    };

    Ok(RouteDecision::new(key, reason))
}
fn py_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch == quote => {
                out.push('\\');
                out.push(ch);
            }
            ch => out.push(ch),
        }
    }
    out.push(quote);
    out
}

fn py_repr_list(items: &[&str]) -> String {
    let body: Vec<String> = items.iter().map(|item| py_repr(item)).collect();
    format!("[{}]", body.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aliases_resolve_to_checkpoints() {
        assert_eq!(normalise_name("EN").unwrap(), ENGLISH);
        assert_eq!(normalise_name("ml").unwrap(), MULTILINGUAL);
        assert_eq!(normalise_name("typed_decisions").unwrap(), TYPED_DECISIONS);
        assert_eq!(normalise_name(" laya ").unwrap(), ENGLISH);
        assert!(normalise_name("gpt").is_err());
    }

    #[test]
    fn language_codes_are_interpreted_like_python() {
        assert_eq!(english_from_code("en_GB.UTF-8"), Some(true));
        assert_eq!(english_from_code("eng"), Some(true));
        assert_eq!(english_from_code("de-DE"), Some(false));
        assert_eq!(english_from_code("und"), None);
        assert_eq!(english_from_code("  "), None);
    }

    #[test]
    fn workflow_matching_is_an_exact_id_set() {
        let questions = json!({
            "action": {}, "category": {}, "churn_risk": {},
            "needs_human": {}, "urgency": {}
        });
        let map = questions.as_object().unwrap();
        assert_eq!(
            match_typed_decisions_workflow(map),
            Some("customer_service")
        );

        let extra = json!({
            "action": {}, "category": {}, "churn_risk": {},
            "needs_human": {}, "urgency": {}, "note": {}
        });
        assert_eq!(match_typed_decisions_workflow(extra.as_object().unwrap()), None);
    }

    #[test]
    fn typed_decisions_needs_an_opt_in() {
        let state = json!("Ticket says the customer is angry.");
        let questions = json!({
            "action": {}, "category": {}, "churn_risk": {},
            "needs_human": {}, "urgency": {}
        });
        let map = questions.as_object().unwrap();

        let decision = route(&state, map, &RouteOptions::default()).unwrap();
        assert_ne!(decision.model, TYPED_DECISIONS);

        let opts = RouteOptions {
            auto_task_detection: true,
            ..Default::default()
        };
        let decision = route(&state, map, &opts).unwrap();
        assert_eq!(decision.model, TYPED_DECISIONS);
        assert_eq!(
            decision.reason,
            "question ids match the 'customer_service' typed-decisions workflow"
        );

        let opts = RouteOptions {
            task: Some("typed_decisions".to_string()),
            ..Default::default()
        };
        let decision = route(&state, map, &opts).unwrap();
        assert_eq!(decision.model, TYPED_DECISIONS);
        assert_eq!(decision.reason, "explicit task='typed_decisions'");
    }
}
