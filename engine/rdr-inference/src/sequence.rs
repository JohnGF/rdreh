//! Faithful port of `laya/common.py`: option rendering, state serialization and
//! the `[CLS] head [SEP] [MASK] option ... [SEP] state [SEP]` token layout.

use crate::config::Config;
use crate::error::{Error, Result};
use serde_json::{Map, Value};
use tokenizers::Tokenizer;

/// Token ids the Python service pulls off its `PreTrainedTokenizerFast`.
#[derive(Debug, Clone)]
pub struct Vocab {
    pub cls: i64,
    pub sep: i64,
    pub mask: i64,
    pub pad: i64,
    /// The surface form of `mask`, e.g. `[MASK]`, stripped from prompts/state text.
    pub mask_token: String,
}

impl Vocab {
    pub fn from_tokenizer(tok: &Tokenizer) -> Result<Self> {
        let get = |token: &str| -> Result<i64> {
            tok.token_to_id(token)
                .map(|id| id as i64)
                .ok_or_else(|| Error::Tokenizer(format!("tokenizer has no {token} token")))
        };
        let mask = get("[MASK]")?;
        Ok(Vocab {
            cls: get("[CLS]")?,
            sep: get("[SEP]")?,
            mask,
            pad: get("[PAD]")?,
            mask_token: tok
                .id_to_token(mask as u32)
                .ok_or_else(|| Error::Tokenizer("mask token id has no surface form".into()))?,
        })
    }
}

/// Mirror of Python's `json.dumps(value, ensure_ascii=False)`: default separators
/// (`, ` and `: `), UTF-8 left unescaped.
pub fn python_json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => out.push_str(&serde_json::to_string(s).expect("string serializes")),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(key).expect("key serializes"));
                out.push_str(": ");
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

/// `common.py:serialize_state`. Strings pass through untouched.
///
/// Objects are written with Python's default separators and `ensure_ascii=False`.
/// `serde_json`'s `Map` is a `BTreeMap`, so object keys are emitted in sorted
/// order; Python emits them in insertion order. The two agree whenever the
/// caller's dict was built in sorted key order (all single-key states, which is
/// the shape the model is trained on).
pub fn serialize_state(state: &Value) -> String {
    match state {
        Value::String(s) => s.clone(),
        other => python_json(other),
    }
}

/// `common.py:render_criterion`.
pub fn render_criterion(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => python_json(other),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QType {
    Choice = 0,
    Score = 1,
    Noul = 2,
}

impl QType {
    pub fn name(self) -> &'static str {
        match self {
            QType::Choice => "choice",
            QType::Score => "score",
            QType::Noul => "noul",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "choice" => Some(QType::Choice),
            "score" => Some(QType::Score),
            "noul" => Some(QType::Noul),
            _ => None,
        }
    }

    pub fn index(self) -> i64 {
        self as i64
    }
}

#[derive(Debug, Clone)]
pub enum Criteria {
    /// `(label, description)` in the order the caller wrote them.
    Choice(Vec<(String, Value)>),
    Score(Vec<Value>),
    Noul {
        false_crit: Value,
        true_crit: Value,
        labels: (String, String),
    },
}

#[derive(Debug, Clone)]
pub struct Question {
    pub kind: QType,
    pub instructions: String,
    pub criteria: Criteria,
}

impl Question {
    pub fn label_count(&self) -> usize {
        match &self.criteria {
            Criteria::Choice(items) => items.len(),
            Criteria::Score(items) => items.len(),
            Criteria::Noul { .. } => 2,
        }
    }
}

fn invalid(question: &str, message: impl Into<String>) -> Error {
    Error::InvalidQuestion {
        question: question.to_string(),
        message: message.into(),
    }
}

/// `agent.py:_to_internal` + `_resolve_noul_labels`.
pub fn normalize_question(qid: &str, qdef: &Value) -> Result<Question> {
    let obj = qdef
        .as_object()
        .ok_or_else(|| invalid(qid, "definition must be an object"))?;
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(qid, "missing string field 'type'"))?;
    let kind = QType::from_name(ty).ok_or_else(|| {
        invalid(
            qid,
            format!("unknown type {ty:?}; expected choice, score or noul"),
        )
    })?;

    let instructions = match obj.get("instructions") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => python_json(other),
    };

    let criteria_value = obj.get("criteria");
    let criteria = match kind {
        QType::Choice => {
            let crit = match criteria_value {
                None | Some(Value::Null) => {
                    return Err(invalid(qid, "a choice question needs 'criteria'"));
                }
                Some(Value::Array(items)) => {
                    let mut pairs = Vec::with_capacity(items.len());
                    for item in items {
                        let label = match item {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            other => {
                                return Err(invalid(
                                    qid,
                                    format!("choice label must be a string, got {other}"),
                                ));
                            }
                        };
                        pairs.push((label, Value::Null));
                    }
                    pairs
                }
                Some(Value::Object(map)) => map
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<Vec<_>>(),
                Some(other) => {
                    return Err(invalid(
                        qid,
                        format!("choice criteria must be a list or object, got {other}"),
                    ));
                }
            };
            if crit.is_empty() {
                return Err(invalid(qid, "a choice question needs at least one option"));
            }
            Criteria::Choice(crit)
        }
        QType::Score => {
            let items = criteria_value
                .and_then(Value::as_array)
                .ok_or_else(|| invalid(qid, "a score question takes 'criteria' as a list"))?;
            if items.is_empty() {
                return Err(invalid(qid, "a score question needs at least one level"));
            }
            if items.iter().any(Value::is_null) {
                return Err(invalid(qid, "score levels must not be null"));
            }
            Criteria::Score(items.clone())
        }
        QType::Noul => {
            let (false_crit, true_crit) = match criteria_value {
                None | Some(Value::Null) => (Value::Null, Value::Null),
                Some(Value::Object(map)) => (
                    map.get("false").cloned().unwrap_or(Value::Null),
                    map.get("true").cloned().unwrap_or(Value::Null),
                ),
                Some(_) => {
                    return Err(invalid(
                        qid,
                        "a noul question takes 'criteria' as an object with optional 'true'/'false'",
                    ));
                }
            };
            let labels = match obj.get("labels") {
                None => default_noul_labels(qid)?,
                Some(Value::Object(map)) => {
                    let get = |key: &str| map.get(key).and_then(Value::as_str);
                    match (get("false"), get("true")) {
                        (Some(f), Some(t)) => validate_noul_labels(qid, f, t)?,
                        _ => {
                            return Err(invalid(
                                qid,
                                "noul labels must map exactly 'false' and 'true' to strings",
                            ));
                        }
                    }
                }
                Some(_) => {
                    return Err(invalid(qid, "noul labels must be an object"));
                }
            };
            Criteria::Noul {
                false_crit,
                true_crit,
                labels,
            }
        }
    };

    Ok(Question {
        kind,
        instructions,
        criteria,
    })
}

fn default_noul_labels(qid: &str) -> Result<(String, String)> {
    validate_noul_labels(qid, "false", "true")
}

fn validate_noul_labels(
    qid: &str,
    false_label: &str,
    true_label: &str,
) -> Result<(String, String)> {
    if false_label.is_empty() || true_label.is_empty() || false_label == true_label {
        return Err(invalid(
            qid,
            "noul labels must be distinct non-empty strings",
        ));
    }
    Ok((false_label.to_string(), true_label.to_string()))
}

fn is_blank(value: &Value) -> bool {
    matches!(value, Value::Null) || matches!(value, Value::String(s) if s.is_empty())
}

/// `common.py:render_options`.
pub fn render_options(q: &Question) -> Vec<String> {
    match &q.criteria {
        Criteria::Choice(items) => items
            .iter()
            .map(|(label, value)| {
                if is_blank(value) {
                    label.clone()
                } else {
                    format!("{label}: {}", render_criterion(value))
                }
            })
            .collect(),
        Criteria::Score(items) => items
            .iter()
            .enumerate()
            .map(|(i, value)| format!("level {i}: {}", render_criterion(value)))
            .collect(),
        Criteria::Noul {
            false_crit,
            true_crit,
            labels,
        } => {
            let false_text = if is_blank(false_crit) {
                "no, the statement does not hold".to_string()
            } else {
                render_criterion(false_crit)
            };
            let true_text = if is_blank(true_crit) {
                "yes, the statement holds".to_string()
            } else {
                render_criterion(true_crit)
            };
            vec![
                format!("{}: {false_text}", labels.0),
                format!("{}: {true_text}", labels.1),
            ]
        }
    }
}

#[derive(Debug, Clone)]
pub struct Sequence {
    pub ids: Vec<i64>,
    pub markers: Vec<i64>,
}

/// Tokenize `text` with no special tokens; truncate from the right when asked.
fn encode_ids(tok: &Tokenizer, text: &str, truncate: Option<usize>) -> Result<Vec<i64>> {
    let enc = tok
        .encode(text, false)
        .map_err(|e| Error::Tokenizer(e.to_string()))?;
    let mut ids: Vec<i64> = enc.get_ids().iter().map(|&id| id as i64).collect();
    if let Some(limit) = truncate {
        ids.truncate(limit);
    }
    Ok(ids)
}

/// Tokenize the shared state once (callers reuse it across questions).
pub fn encode_state(tok: &Tokenizer, vocab: &Vocab, state: &Value) -> Result<Vec<i64>> {
    let text = serialize_state(state).replace(&vocab.mask_token, " ");
    encode_ids(tok, &text, None)
}

/// `common.py:build_sequence` with `option_order = None`, `truncate_left = False`
/// and `state_ids` supplied by the caller.
pub fn build_sequence(
    tok: &Tokenizer,
    vocab: &Vocab,
    cfg: &Config,
    q: &Question,
    state_ids: &[i64],
) -> Result<Sequence> {
    let max_len = cfg.max_len;
    let head_max_len = cfg.head_max_len;

    let options = render_options(q);
    let instructions = q.instructions.replace(&vocab.mask_token, " ");
    let head_text = format!("{} question: {}", q.kind.name(), instructions);
    let mut head_ids = encode_ids(tok, &head_text, None)?;

    let mut opt_ids: Vec<Vec<i64>> = Vec::with_capacity(options.len());
    for option in &options {
        let text = format!(" {}", option.replace(&vocab.mask_token, " "));
        let mut ids = encode_ids(tok, &text, None)?;
        ids.truncate(48);
        let mut with_mask = Vec::with_capacity(ids.len() + 1);
        with_mask.push(vocab.mask);
        with_mask.extend(ids);
        opt_ids.push(with_mask);
    }

    let mut opt_budget = head_max_len as i64 - opt_ids.iter().map(Vec::len).sum::<usize>() as i64;
    if opt_budget < 16 {
        let n = opt_ids.len().max(1) as i64;
        let per = (4i64).max((head_max_len as i64 - 16) / n) as usize;
        for ids in &mut opt_ids {
            ids.truncate(per);
        }
        opt_budget = head_max_len as i64 - opt_ids.iter().map(Vec::len).sum::<usize>() as i64;
    }
    let head_keep = (opt_budget.max(8)) as usize;
    head_ids.truncate(head_keep);

    let mut ids = Vec::with_capacity(max_len);
    ids.push(vocab.cls);
    ids.extend(head_ids);
    ids.push(vocab.sep);

    let mut markers = Vec::with_capacity(opt_ids.len());
    for option in opt_ids {
        markers.push(ids.len() as i64);
        ids.extend(option);
    }
    ids.push(vocab.sep);

    let room = max_len.saturating_sub(ids.len()).saturating_sub(1);
    let take = room.min(state_ids.len());
    ids.extend_from_slice(&state_ids[..take]);
    ids.push(vocab.sep);
    ids.truncate(max_len);
    markers.retain(|&m| (m as usize) < max_len);

    Ok(Sequence { ids, markers })
}

/// Convenience wrapper used by tests and the oracle script: normalize a raw question
/// definition and build its sequence against an already-encoded state.
pub fn sequence_for(
    tok: &Tokenizer,
    vocab: &Vocab,
    cfg: &Config,
    state_ids: &[i64],
    qid: &str,
    qdef: &Value,
) -> Result<Sequence> {
    let q = normalize_question(qid, qdef)?;
    build_sequence(tok, vocab, cfg, &q, state_ids)
}

/// Build an ordered `Map` copy so answers keep question order.
pub fn ordered_questions(questions: &Map<String, Value>) -> Result<Vec<(String, Question)>> {
    questions
        .iter()
        .map(|(qid, def)| normalize_question(qid, def).map(|q| (qid.clone(), q)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(value: Value) -> Question {
        normalize_question("q", &value).expect("valid question")
    }

    #[test]
    fn choice_without_descriptions_renders_labels() {
        let q =
            q(json!({"type": "choice", "instructions": "pick", "criteria": {"a": null, "b": ""}}));
        assert_eq!(render_options(&q), vec!["a", "b"]);
    }

    #[test]
    fn choice_with_descriptions_renders_label_colon_text() {
        let q = q(json!({"type": "choice", "instructions": "pick",
                         "criteria": {"a": "first", "b": {"note": 2}}}));
        assert_eq!(render_options(&q), vec!["a: first", "b: {\"note\": 2}"]);
    }

    #[test]
    fn choice_list_normalizes_to_labels_in_order() {
        let q = q(json!({"type": "choice", "instructions": "pick", "criteria": ["z", "a"]}));
        assert_eq!(render_options(&q), vec!["z", "a"]);
        assert_eq!(q.label_count(), 2);
    }

    #[test]
    fn score_levels_are_prefixed() {
        let q = q(json!({"type": "score", "instructions": "rate", "criteria": ["none", "some"]}));
        assert_eq!(render_options(&q), vec!["level 0: none", "level 1: some"]);
    }

    #[test]
    fn noul_defaults_match_python() {
        let q = q(json!({"type": "noul", "instructions": "does it"}));
        assert_eq!(
            render_options(&q),
            vec![
                "false: no, the statement does not hold",
                "true: yes, the statement holds",
            ]
        );
    }

    #[test]
    fn noul_custom_labels_and_criteria() {
        let q = q(json!({
            "type": "noul",
            "instructions": "does it",
            "criteria": {"false": "nope", "true": {"why": "yes"}},
            "labels": {"false": "no", "true": "yes"}
        }));
        assert_eq!(
            render_options(&q),
            vec!["no: nope", "yes: {\"why\": \"yes\"}"]
        );
    }

    #[test]
    fn serialize_state_matches_python_default_separators() {
        let state = json!({"items": [1, "a"], "n": 1, "ok": true, "text": "héllo"});
        assert_eq!(
            serialize_state(&state),
            "{\"items\": [1, \"a\"], \"n\": 1, \"ok\": true, \"text\": \"héllo\"}"
        );
    }

    #[test]
    fn dict_keys_follow_insertion_order_like_python() {
        // Option order is semantic: reordering criteria changes the answer.
        let state = json!({"z": 1, "a": 2});
        assert_eq!(serialize_state(&state), "{\"z\": 1, \"a\": 2}");
    }

    #[test]
    fn strings_pass_through_serialization_and_rendering() {
        assert_eq!(serialize_state(&json!("raw")), "raw");
        assert_eq!(render_criterion(&json!("raw")), "raw");
    }
}
