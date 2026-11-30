//! Opt-in embedding shortlist for high-cardinality choice questions.
//!
//! Mirrors the deterministic half of `laya/shortlist.py`: criteria normalisation, prompt text
//! construction (`serialize_state` + `render_options`), cosine similarity, stable top-`k`
//! ordering, and the question/answer shaping `predict_shortlist` performs before it calls the
//! model.
//!
//! The embedding itself is the only non-deterministic, weight-carrying step, so it sits behind
//! [`Embedder`]. [`NoEmbedder`] is the explicit "no backend" implementation: it returns
//! [`ShortlistError::NoEmbeddingBackend`] rather than inventing a ranking. This crate never
//! links ONNX, tokenizers or torch.
//!
//! Prompt text is built with [`crate::pycompat::json_dumps`], so object-valued states must
//! already be in sorted key order for the bytes to match Python exactly.

use std::fmt;

use serde_json::{Map, Value};

use crate::pycompat::{eq, json_dumps, repr, str_value, type_name};

/// Default number of labels kept per choice question. Matches `shortlist.DEFAULT_SHORTLIST_K`.
pub const DEFAULT_SHORTLIST_K: usize = 20;

/// Produces one embedding row per input text.
///
/// Implementations must return `rows.len() == texts.len()` with a constant, non-zero row
/// width; [`rank`] validates that and reports [`ShortlistError::EmbeddingShape`] otherwise.
pub trait Embedder {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f64>>, ShortlistError>;
}

/// The "no backend" embedder: every call is an explicit error.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoEmbedder;

impl Embedder for NoEmbedder {
    fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<f64>>, ShortlistError> {
        Err(ShortlistError::NoEmbeddingBackend)
    }
}

/// A shortlist request that cannot be answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortlistError {
    /// `k` must be a positive integer.
    InvalidK(u64),
    /// Choice criteria must be a dict or a list.
    CriteriaType(&'static str),
    /// Choice criteria must contain at least one option.
    EmptyCriteria,
    /// A label appears twice; the payload is its Python `repr`.
    DuplicateLabel(String),
    /// A choice question has no `criteria` key; the payload is the question id.
    MissingCriteria(String),
    /// No embedding backend was supplied.
    NoEmbeddingBackend,
    /// The embedder returned the wrong number of rows or a zero-width row.
    EmbeddingShape {
        expected: usize,
        rows: usize,
        dim: usize,
    },
}

impl fmt::Display for ShortlistError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShortlistError::InvalidK(k) => {
                write!(formatter, "k must be a positive integer, got {k}")
            }
            ShortlistError::CriteriaType(name) => write!(
                formatter,
                "choice criteria must be a dict or list, got {name}"
            ),
            ShortlistError::EmptyCriteria => {
                write!(
                    formatter,
                    "choice criteria must contain at least one option"
                )
            }
            ShortlistError::DuplicateLabel(label) => {
                write!(formatter, "choice criteria label {label} is duplicated")
            }
            ShortlistError::MissingCriteria(question) => {
                write!(
                    formatter,
                    "question {question} is a choice but has no criteria"
                )
            }
            ShortlistError::NoEmbeddingBackend => write!(
                formatter,
                "no embedding backend: this build cannot shortlist without an Embedder"
            ),
            ShortlistError::EmbeddingShape {
                expected,
                rows,
                dim,
            } => write!(
                formatter,
                "embed_fn must return an array of shape ({expected}, dim), got ({rows}, {dim})"
            ),
        }
    }
}

impl std::error::Error for ShortlistError {}

/// The outcome of ranking one choice question.
#[derive(Debug, Clone, PartialEq)]
pub struct RankOutcome {
    /// Labels in ranked order (or the original order when `passthrough`).
    pub labels: Vec<Value>,
    /// Similarity per kept label; `None` when the whole set passes through.
    pub scores: Option<Vec<f64>>,
    /// True when `k` covered every label, so no embedding was needed.
    pub passthrough: bool,
    /// Number of candidate labels before reduction.
    pub n: usize,
}

/// Reduced questions plus the `shortlist` metadata block `predict_shortlist` attaches.
#[derive(Debug, Clone, PartialEq)]
pub struct ShortlistResult {
    pub questions: Map<String, Value>,
    pub meta: Map<String, Value>,
}

/// `_criteria_items`: ordered `(label, description)` pairs from a dict or a list of labels.
pub fn criteria_items(criteria: &Value) -> Result<Vec<(Value, Option<Value>)>, ShortlistError> {
    let items: Vec<(Value, Option<Value>)> = match criteria {
        Value::Object(map) => map
            .iter()
            .map(|(label, value)| (Value::String(label.clone()), Some(value.clone())))
            .collect(),
        Value::Array(labels) => labels.iter().map(|label| (label.clone(), None)).collect(),
        other => return Err(ShortlistError::CriteriaType(type_name(other))),
    };
    if items.is_empty() {
        return Err(ShortlistError::EmptyCriteria);
    }
    let mut seen: Vec<Value> = Vec::with_capacity(items.len());
    for (label, _) in &items {
        if seen.iter().any(|other| eq(other, label)) {
            return Err(ShortlistError::DuplicateLabel(repr(label)));
        }
        seen.push(label.clone());
    }
    Ok(items)
}

/// `_query_text`: the state body, prefixed by the question instruction when present.
pub fn query_text(state: &Value, instructions: Option<&Value>) -> String {
    let body = match state {
        Value::String(text) => text.clone(),
        other => json_dumps(other),
    };
    match instructions {
        None => body,
        Some(Value::String(text)) if text.is_empty() => body,
        Some(Value::String(text)) => format!("{text}\n{body}"),
        Some(other) => format!("{}\n{body}", json_dumps(other)),
    }
}

/// `render_criterion`: strings pass through, everything else becomes compact JSON.
pub fn render_criterion(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => json_dumps(other),
    }
}

/// `render_options`: one option string per label, in criteria order.
pub fn option_texts(items: &[(Value, Option<Value>)]) -> Vec<String> {
    items
        .iter()
        .map(|(label, value)| match value {
            None | Some(Value::Null) => str_value(label),
            Some(Value::String(text)) if text.is_empty() => str_value(label),
            Some(description) => format!("{}: {}", str_value(label), render_criterion(description)),
        })
        .collect()
}

fn norm(vector: &[f64]) -> f64 {
    vector.iter().map(|value| value * value).sum::<f64>().sqrt()
}

fn dot(left: &[f64], right: &[f64]) -> f64 {
    left.iter().zip(right).map(|(a, b)| a * b).sum()
}

/// `_cosine`: per-document cosine similarity against `query`, clipped to `[-1.0, 1.0]`.
pub fn cosine(query: &[f64], docs: &[Vec<f64>]) -> Vec<f64> {
    let query_norm = norm(query);
    if query_norm == 0.0 || docs.is_empty() {
        return vec![0.0; docs.len()];
    }
    docs.iter()
        .map(|doc| {
            let denominator = norm(doc) * query_norm;
            if denominator > 0.0 {
                (dot(doc, query) / denominator).clamp(-1.0, 1.0)
            } else {
                0.0
            }
        })
        .collect()
}

/// `np.nan_to_num`: NaN and both infinities collapse to zero before scoring.
fn sanitise(rows: Vec<Vec<f64>>) -> Vec<Vec<f64>> {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| if value.is_finite() { value } else { 0.0 })
                .collect()
        })
        .collect()
}

/// `_embeddings`: call the embedder, sanitise non-finite cells and validate the shape.
fn embeddings(embedder: &dyn Embedder, texts: &[String]) -> Result<Vec<Vec<f64>>, ShortlistError> {
    let rows = sanitise(embedder.embed(texts)?);
    let dim = rows.first().map(Vec::len).unwrap_or(0);
    let ragged = rows.iter().any(|row| row.len() != dim);
    if rows.len() != texts.len() || dim < 1 || ragged {
        return Err(ShortlistError::EmbeddingShape {
            expected: texts.len(),
            rows: rows.len(),
            dim,
        });
    }
    Ok(rows)
}

/// `_check_k`: `k` must be at least one.
fn check_k(k: usize) -> Result<usize, ShortlistError> {
    if k < 1 {
        return Err(ShortlistError::InvalidK(0));
    }
    Ok(k)
}

/// `_rank`: keep the top `k` labels by cosine similarity, ties in criteria order.
pub fn rank(
    state: &Value,
    criteria: &Value,
    embedder: &dyn Embedder,
    k: usize,
    instructions: Option<&Value>,
) -> Result<RankOutcome, ShortlistError> {
    let checked = check_k(k)?;
    let items = criteria_items(criteria)?;
    let n = items.len();
    if checked >= n {
        return Ok(RankOutcome {
            labels: items.into_iter().map(|(label, _)| label).collect(),
            scores: None,
            passthrough: true,
            n,
        });
    }

    let query = query_text(state, instructions);
    let mut texts = Vec::with_capacity(n + 1);
    texts.push(query);
    texts.extend(option_texts(&items));
    let rows = embeddings(embedder, &texts)?;
    let sims = cosine(&rows[0], &rows[1..]);

    // `np.argsort(-sims, kind="mergesort")`: descending, stable, so equal scores keep the
    // earlier label. Rust's `sort_by` is also stable.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|left, right| {
        sims[*right]
            .partial_cmp(&sims[*left])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    order.truncate(checked);

    Ok(RankOutcome {
        labels: order.iter().map(|index| items[*index].0.clone()).collect(),
        scores: Some(order.iter().map(|index| sims[*index]).collect()),
        passthrough: false,
        n,
    })
}

/// `shortlist_choice`: the ranked labels only.
pub fn shortlist_choice(
    state: &Value,
    criteria: &Value,
    embedder: &dyn Embedder,
    k: usize,
    instructions: Option<&Value>,
) -> Result<Vec<Value>, ShortlistError> {
    Ok(rank(state, criteria, embedder, k, instructions)?.labels)
}

/// `_subset_criteria`: keep the original dict shape, or the reduced label list.
fn subset_criteria(criteria: &Value, labels: &[Value]) -> Value {
    match criteria {
        Value::Object(map) => {
            let mut reduced = Map::new();
            for label in labels {
                if let Value::String(key) = label
                    && let Some(value) = map.get(key)
                {
                    reduced.insert(key.clone(), value.clone());
                }
            }
            Value::Object(reduced)
        }
        _ => Value::Array(labels.to_vec()),
    }
}

/// The half of `predict_shortlist` that runs before the model: reduce every choice question
/// and collect the `shortlist` metadata block.
///
/// The caller is responsible for invoking the model on `questions` and for attaching `meta`
/// under the `"shortlist"` key, exactly as `predict_shortlist` does.
pub fn shortlist_questions(
    state: &Value,
    questions: &Map<String, Value>,
    embedder: &dyn Embedder,
    k: usize,
) -> Result<ShortlistResult, ShortlistError> {
    let checked = check_k(k)?;
    let mut reduced = Map::new();
    let mut meta = Map::new();

    for (question_id, definition) in questions {
        let is_choice = definition
            .as_object()
            .is_some_and(|object| object.get("type").and_then(Value::as_str) == Some("choice"));
        if !is_choice {
            reduced.insert(question_id.clone(), definition.clone());
            continue;
        }
        let object = definition.as_object().expect("checked above");
        let Some(criteria) = object.get("criteria") else {
            return Err(ShortlistError::MissingCriteria(repr(&Value::String(
                question_id.clone(),
            ))));
        };
        let instructions = object.get("instructions");
        let outcome = rank(state, criteria, embedder, checked, instructions)?;
        let mut entry = Map::new();
        entry.insert("labels".to_string(), Value::Array(outcome.labels.clone()));
        entry.insert(
            "scores".to_string(),
            match &outcome.scores {
                Some(scores) => Value::Array(
                    scores
                        .iter()
                        .map(|score| {
                            serde_json::Number::from_f64(*score).map_or(Value::Null, Value::Number)
                        })
                        .collect(),
                ),
                None => Value::Null,
            },
        );
        entry.insert("k".to_string(), Value::from(checked));
        entry.insert("n".to_string(), Value::from(outcome.n));
        entry.insert("passthrough".to_string(), Value::Bool(outcome.passthrough));
        meta.insert(question_id.clone(), Value::Object(entry));

        if outcome.passthrough {
            reduced.insert(question_id.clone(), definition.clone());
            continue;
        }
        let mut updated = object.clone();
        updated.insert(
            "criteria".to_string(),
            subset_criteria(criteria, &outcome.labels),
        );
        reduced.insert(question_id.clone(), Value::Object(updated));
    }

    Ok(ShortlistResult {
        questions: reduced,
        meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixed(Vec<Vec<f64>>);

    impl Embedder for Fixed {
        fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<f64>>, ShortlistError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn passthrough_uses_no_embedder() {
        let outcome = rank(&json!("s"), &json!(["a", "b"]), &NoEmbedder, 2, None).unwrap();
        assert!(outcome.passthrough);
        assert_eq!(outcome.labels, vec![json!("a"), json!("b")]);
        assert_eq!(outcome.scores, None);
        assert_eq!(outcome.n, 2);
    }

    #[test]
    fn zero_k_is_rejected_before_criteria() {
        assert_eq!(
            rank(&json!("s"), &json!([]), &NoEmbedder, 0, None),
            Err(ShortlistError::InvalidK(0))
        );
    }

    #[test]
    fn no_backend_is_an_error_not_a_ranking() {
        let error = shortlist_choice(&json!("s"), &json!(["a", "b", "c"]), &NoEmbedder, 2, None)
            .unwrap_err();
        assert_eq!(error, ShortlistError::NoEmbeddingBackend);
    }

    #[test]
    fn ties_keep_criteria_order() {
        let embedder = Fixed(vec![
            vec![1.0, 0.0],
            vec![1.0, 0.0],
            vec![1.0, 0.0],
            vec![0.5, 0.0],
        ]);
        let labels =
            shortlist_choice(&json!("s"), &json!(["a", "b", "c"]), &embedder, 2, None).unwrap();
        assert_eq!(labels, vec![json!("a"), json!("b")]);
    }

    #[test]
    fn query_text_matches_python_separators() {
        assert_eq!(
            query_text(&json!({"a": 1, "b": [1, 2]}), None),
            "{\"a\": 1, \"b\": [1, 2]}"
        );
        assert_eq!(
            query_text(&json!("body"), Some(&json!("pick"))),
            "pick\nbody"
        );
        assert_eq!(query_text(&json!("body"), Some(&json!(""))), "body");
        assert_eq!(
            query_text(&json!("body"), Some(&json!({"k": 1}))),
            "{\"k\": 1}\nbody"
        );
    }

    #[test]
    fn option_texts_follow_render_options() {
        let items = criteria_items(&json!({"a": null, "b": "", "c": 3, "d": "text"})).unwrap();
        assert_eq!(option_texts(&items), vec!["a", "b", "c: 3", "d: text"]);
    }
}
