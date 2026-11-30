//! Request guardrails for unauthenticated remote input.
//!
//! Ported from `laya/serve.py` (`MAX_QUESTIONS`, `MAX_STATE_CHARS`, `_check_request_limits`).
//! The state is tokenized once per question and collated into a single tensor, so an unbounded
//! body can OOM the worker; the limits are checked before any inference work happens.

use std::fmt;

use serde_json::{Map, Value};

/// Maximum number of questions accepted in one request. Matches `serve.MAX_QUESTIONS`.
pub const MAX_QUESTIONS: usize = 64;

/// Maximum number of characters accepted in the serialized state. Matches
/// `serve.MAX_STATE_CHARS`.
pub const MAX_STATE_CHARS: usize = 50000;

/// A rejected request. Each variant carries the observed size and the limit, so callers can
/// report the same numbers the Python server does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardrailError {
    /// `state` was absent from the request body.
    MissingState,
    /// `questions` was absent or was not a JSON object.
    InvalidQuestions,
    /// More than [`MAX_QUESTIONS`] questions were sent.
    TooManyQuestions { count: usize, limit: usize },
    /// The serialized state exceeded [`MAX_STATE_CHARS`].
    StateTooLarge { chars: usize, limit: usize },
}

impl GuardrailError {
    /// HTTP status the Python server uses for this rejection.
    pub fn status(&self) -> u16 {
        match self {
            GuardrailError::MissingState | GuardrailError::InvalidQuestions => 400,
            GuardrailError::TooManyQuestions { .. } | GuardrailError::StateTooLarge { .. } => 413,
        }
    }

    /// Machine-readable discriminator for JSON error bodies.
    pub fn code(&self) -> &'static str {
        match self {
            GuardrailError::MissingState => "missing_state",
            GuardrailError::InvalidQuestions => "invalid_questions",
            GuardrailError::TooManyQuestions { .. } => "too_many_questions",
            GuardrailError::StateTooLarge { .. } => "state_too_large",
        }
    }

    /// Human-readable detail, worded as in `serve._check_request_limits`.
    pub fn detail(&self) -> String {
        match self {
            GuardrailError::MissingState => "'state' is required".to_string(),
            GuardrailError::InvalidQuestions => "'questions' must be an object".to_string(),
            GuardrailError::TooManyQuestions { count, limit } => {
                format!("too many questions ({count} > {limit})")
            }
            GuardrailError::StateTooLarge { chars, limit } => {
                format!("state too large ({chars} > {limit} chars)")
            }
        }
    }
}

impl fmt::Display for GuardrailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail())
    }
}

impl std::error::Error for GuardrailError {}

/// Number of characters `serve._check_request_limits` would measure for this state.
///
/// A JSON string is measured as-is, which is exactly Python's `len(state)`. Any other value is
/// measured on its compact JSON serialization; Python used `len(str(state))`, i.e. `repr`, so a
/// structured state can differ by punctuation. Non-string states are bounded by the same limit
/// either way.
pub fn serialized_state_chars(state: &Value) -> usize {
    match state {
        Value::String(s) => s.chars().count(),
        other => serde_json::to_string(other)
            .map(|s| s.chars().count())
            .unwrap_or(MAX_STATE_CHARS + 1),
    }
}

/// Validate a state against [`MAX_STATE_CHARS`].
pub fn check_state(state: &Value) -> Result<(), GuardrailError> {
    if state.is_null() {
        return Err(GuardrailError::MissingState);
    }
    let chars = serialized_state_chars(state);
    if chars > MAX_STATE_CHARS {
        return Err(GuardrailError::StateTooLarge {
            chars,
            limit: MAX_STATE_CHARS,
        });
    }
    Ok(())
}

/// Validate a question map against [`MAX_QUESTIONS`].
pub fn check_questions(questions: &Map<String, Value>) -> Result<(), GuardrailError> {
    let count = questions.len();
    if count > MAX_QUESTIONS {
        return Err(GuardrailError::TooManyQuestions {
            count,
            limit: MAX_QUESTIONS,
        });
    }
    Ok(())
}

/// Validate a whole inference request the way `serve._check_request_limits` does.
///
/// `serve.py` requires both a state and a questions object for `/v1/systemone`, so `None` for
/// either is a rejection rather than a silent default.
pub fn validate_request(
    state: Option<&Value>,
    questions: Option<&Map<String, Value>>,
) -> Result<(), GuardrailError> {
    match state {
        Some(state) => check_state(state)?,
        None => return Err(GuardrailError::MissingState),
    }
    match questions {
        Some(questions) => check_questions(questions),
        None => Err(GuardrailError::InvalidQuestions),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn questions(n: usize) -> Map<String, Value> {
        let mut map = Map::new();
        for i in 0..n {
            map.insert(format!("q{i}"), json!({"type": "choice", "criteria": ["a", "b"]}));
        }
        map
    }

    #[test]
    fn limits_match_the_python_server() {
        assert_eq!(MAX_QUESTIONS, 64);
        assert_eq!(MAX_STATE_CHARS, 50000);
    }

    #[test]
    fn question_count_boundary() {
        assert!(check_questions(&questions(64)).is_ok());
        assert_eq!(
            check_questions(&questions(65)),
            Err(GuardrailError::TooManyQuestions {
                count: 65,
                limit: 64
            })
        );
        if let Err(err) = check_questions(&questions(65)) {
            assert_eq!(err.status(), 413);
            assert_eq!(err.code(), "too_many_questions");
            assert_eq!(err.detail(), "too many questions (65 > 64)");
        }
    }

    #[test]
    fn state_length_boundary() {
        let ok = Value::String("x".repeat(50000));
        assert!(check_state(&ok).is_ok());

        let too_long = Value::String("x".repeat(50001));
        assert_eq!(
            check_state(&too_long),
            Err(GuardrailError::StateTooLarge {
                chars: 50001,
                limit: 50000
            })
        );
        if let Err(err) = check_state(&too_long) {
            assert_eq!(err.status(), 413);
            assert_eq!(err.code(), "state_too_large");
            assert_eq!(err.detail(), "state too large (50001 > 50000 chars)");
        }
    }

    #[test]
    fn state_length_is_counted_in_characters_not_bytes() {
        // 25_000 three-byte chars are 75_000 bytes but exactly 25_000 characters.
        let state = Value::String("€".repeat(25_000));
        assert_eq!(serialized_state_chars(&state), 25_000);
        assert!(check_state(&state).is_ok());
    }

    #[test]
    fn missing_state_and_questions_are_rejected() {
        assert_eq!(validate_request(None, None), Err(GuardrailError::MissingState));
        let state = json!("hello");
        assert_eq!(
            validate_request(Some(&state), None),
            Err(GuardrailError::InvalidQuestions)
        );
        let qs = questions(1);
        assert!(validate_request(Some(&state), Some(&qs)).is_ok());
    }

    #[test]
    fn null_state_is_missing() {
        assert_eq!(check_state(&Value::Null), Err(GuardrailError::MissingState));
    }
}
