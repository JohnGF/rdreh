//! Schema-driven decisions: turn a JSON schema into Laya questions.
//!
//! Mirrors the pure-logic half of `laya/structured.py`. The mapping is the documented Python
//! subset: an object of properties, each an enum choice, a boolean, or a bounded integer scale.
//! Free strings, arrays and nested objects are rejected with a [`SchemaError`] whose message
//! names the offending path.
//!
//! Pydantic objects cannot cross the FFI boundary, so [`schema_of`] only accepts a JSON schema
//! and [`questions_from_pydantic`] is an explicit typed "unsupported" error instead of a
//! silent guess. `decide()` (which needs a model runner) is not ported: callers plan the
//! questions here, run their own predictor, then call [`project_answers`] and [`details`].
//!
//! Deliberate deviations, all typed rather than silent:
//!
//! * [`answers_to_json`] takes `(schema, answers)`; Python's `answers_to_json(answers, schema)`
//!   is easy to call backwards across the FFI.
//! * A non-list `enum` and boolean `minimum`/`maximum` are rejected. Python iterates the
//!   former and accepts `True` as an integer for the latter.
//! * A non-object answer raises [`SchemaError`] where Python raises `AttributeError`.
//! * `details()` drops Python's unused `result` argument.

use std::collections::BTreeSet;
use std::fmt;

use serde_json::{Map, Value, json};

use crate::pycompat::{round_half_even, round4, str_value, truthy, type_name};

/// Maximum number of properties in one schema. Matches `structured.MAX_PROPERTIES`.
pub const MAX_PROPERTIES: usize = 32;
/// Maximum number of options in one enum. Matches `structured.MAX_OPTIONS`.
pub const MAX_OPTIONS: usize = 32;
/// Maximum number of score levels. Matches `structured.MAX_SCORE_LEVELS`.
pub const MAX_SCORE_LEVELS: i64 = 10;

/// A schema cannot be expressed as Laya questions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaError {
    pub message: String,
}

impl SchemaError {
    fn new(message: impl Into<String>) -> Self {
        SchemaError {
            message: message.into(),
        }
    }

    /// The Python module has no such error: pydantic introspection needs the Python runtime.
    pub fn pydantic_unsupported() -> Self {
        SchemaError::new(
            "cannot introspect a pydantic model from Rust; pass its JSON schema instead",
        )
    }
}

impl fmt::Display for SchemaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SchemaError {}

/// The question kind one schema property maps onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Choice,
    Noul,
    Score,
}

impl FieldKind {
    /// The Python `_Field.kind` string.
    pub fn as_str(self) -> &'static str {
        match self {
            FieldKind::Choice => "choice",
            FieldKind::Noul => "noul",
            FieldKind::Score => "score",
        }
    }
}

/// One planned field: the question plus the answer projection metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub kind: FieldKind,
    pub question: Map<String, Value>,
    /// Choice only: `(label, value)` in option order.
    pub options: Vec<(String, Value)>,
    /// Score only: the value of level 0.
    pub minimum: Option<i64>,
}

/// The detailed result of a decision, mirroring `structured.DecisionResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResult {
    pub values: Map<String, Value>,
    /// Per-answer confidence, as JSON numbers (Python floats).
    pub confidence: Map<String, Value>,
    pub probabilities: Map<String, Value>,
}

fn described(description: Option<&Value>, fallback: &str) -> Value {
    match description {
        Some(value) if truthy(value) => value.clone(),
        _ => Value::String(fallback.to_string()),
    }
}

fn enum_field(
    path: &str,
    name: &str,
    values: &[Value],
    description: Option<&Value>,
) -> Result<Field, SchemaError> {
    if values.len() > MAX_OPTIONS {
        return Err(SchemaError::new(format!(
            "{path}: {} options exceeds MAX_OPTIONS={MAX_OPTIONS}",
            values.len()
        )));
    }
    if values.is_empty() {
        return Err(SchemaError::new(format!(
            "{path}: 'enum' must not be empty"
        )));
    }
    if values.iter().all(Value::is_boolean) {
        return Ok(noul_field(name, description));
    }

    let mut options: Vec<(String, Value)> = Vec::with_capacity(values.len());
    for value in values {
        let label = match value {
            Value::Null => "null".to_string(),
            other => str_value(other),
        };
        options.push((label, value.clone()));
    }
    let mut seen = BTreeSet::new();
    for (label, _) in &options {
        if !seen.insert(label.clone()) {
            return Err(SchemaError::new(format!(
                "{path}: enum values produce duplicate choice labels"
            )));
        }
    }

    let mut criteria = Map::new();
    for (label, _) in &options {
        criteria.insert(label.clone(), Value::Null);
    }
    let question = Map::from_iter([
        ("type".to_string(), json!("choice")),
        (
            "instructions".to_string(),
            described(description, &format!("What is `{name}`?")),
        ),
        ("criteria".to_string(), Value::Object(criteria)),
    ]);
    Ok(Field {
        name: name.to_string(),
        kind: FieldKind::Choice,
        question,
        options,
        minimum: None,
    })
}

fn noul_field(name: &str, description: Option<&Value>) -> Field {
    let question = Map::from_iter([
        ("type".to_string(), json!("noul")),
        (
            "instructions".to_string(),
            described(description, &format!("Is `{name}` true?")),
        ),
    ]);
    Field {
        name: name.to_string(),
        kind: FieldKind::Noul,
        question,
        options: Vec::new(),
        minimum: None,
    }
}

fn score_field(
    path: &str,
    name: &str,
    prop: &Map<String, Value>,
    description: Option<&Value>,
) -> Result<Field, SchemaError> {
    let bounds = (
        prop.get("minimum").and_then(Value::as_i64),
        prop.get("maximum").and_then(Value::as_i64),
    );
    let (Some(lo), Some(hi)) = bounds else {
        return Err(SchemaError::new(format!(
            "{path}: a numeric field needs integer 'minimum' and 'maximum' to become a score"
        )));
    };
    if hi < lo {
        return Err(SchemaError::new(format!(
            "{path}: 'maximum' {hi} is below 'minimum' {lo}"
        )));
    }
    let span = hi - lo + 1;
    if span > MAX_SCORE_LEVELS {
        return Err(SchemaError::new(format!(
            "{path}: {span} levels exceeds MAX_SCORE_LEVELS={MAX_SCORE_LEVELS}; narrow the range or use an enum"
        )));
    }
    let criteria: Vec<Value> = (lo..=hi)
        .map(|level| Value::String(level.to_string()))
        .collect();
    let question = Map::from_iter([
        ("type".to_string(), json!("score")),
        (
            "instructions".to_string(),
            described(description, &format!("Score `{name}` from {lo} to {hi}")),
        ),
        ("criteria".to_string(), Value::Array(criteria)),
    ]);
    Ok(Field {
        name: name.to_string(),
        kind: FieldKind::Score,
        question,
        options: Vec::new(),
        minimum: Some(lo),
    })
}

fn field(path: &str, name: &str, prop: &Value) -> Result<Field, SchemaError> {
    let Value::Object(prop) = prop else {
        return Err(SchemaError::new(format!(
            "{path}: property must be an object, got {}",
            type_name(prop)
        )));
    };
    let description = prop.get("description");

    // Pydantic v2 renders `Optional[X]` as `{"anyOf": [<X>, {"type": "null"}]}`.
    let union = prop
        .get("anyOf")
        .filter(|value| truthy(value))
        .or_else(|| prop.get("oneOf").filter(|value| truthy(value)));
    if let Some(union) = union {
        let branches: Vec<&Value> = match union {
            Value::Array(branches) => branches
                .iter()
                .filter(|branch| {
                    branch.as_object().is_some_and(|object| {
                        object.get("type").and_then(Value::as_str) != Some("null")
                    })
                })
                .collect(),
            _ => Vec::new(),
        };
        if branches.len() != 1 {
            return Err(SchemaError::new(format!(
                "{path}: only 'Optional[...]' unions (one non-null branch) are supported, got {}",
                branches.len()
            )));
        }
        let mut branch = branches[0]
            .as_object()
            .expect("filtered to objects")
            .clone();
        if !branch.contains_key("description")
            && let Some(description) = description
        {
            branch.insert("description".to_string(), description.clone());
        }
        return field(path, name, &Value::Object(branch));
    }

    if let Some(value) = prop.get("const") {
        return enum_field(path, name, std::slice::from_ref(value), description);
    }
    if let Some(values) = prop.get("enum") {
        let Value::Array(values) = values else {
            return Err(SchemaError::new(format!(
                "{path}: 'enum' must be a list, got {}",
                type_name(values)
            )));
        };
        return enum_field(path, name, values, description);
    }

    let mut jtype = prop.get("type");
    if let Some(Value::Array(types)) = jtype {
        let non_null: Vec<&Value> = types
            .iter()
            .filter(|kind| kind.as_str() != Some("null"))
            .collect();
        if non_null.len() > 1 {
            return Err(SchemaError::new(format!(
                "{path}: 'type' has multiple non-null types; unions are not supported"
            )));
        }
        jtype = non_null.first().copied();
    }

    match jtype.and_then(Value::as_str) {
        Some("boolean") => Ok(noul_field(name, description)),
        Some("string") => Err(SchemaError::new(format!(
            "{path}: a free string cannot be a fixed option set; use 'enum' or a boolean"
        ))),
        Some("integer") | Some("number") => score_field(path, name, prop, description),
        Some("array") => Err(SchemaError::new(format!(
            "{path}: arrays are not supported; ask one field per element"
        ))),
        Some("object") => Err(SchemaError::new(format!(
            "{path}: nested objects are not supported; flatten the schema"
        ))),
        _ if prop.contains_key("$ref") => Err(SchemaError::new(format!(
            "{path}: $ref/recursion is not supported; flatten the schema"
        ))),
        _ => Err(SchemaError::new(format!(
            "{path}: unsupported schema {}",
            crate::pycompat::repr(&Value::Object(prop.clone()))
        ))),
    }
}

/// `plan_from_json_schema`: validate a JSON schema and plan one field per property.
pub fn plan_from_json_schema(schema: &Value) -> Result<Vec<Field>, SchemaError> {
    let Value::Object(schema) = schema else {
        return Err(SchemaError::new(format!(
            "expected a JSON schema object, got {}",
            type_name(schema)
        )));
    };
    // `schema.get("type") not in (None, "object")`: a missing or JSON-null type is accepted.
    let top_level_ok = match schema.get("type") {
        None | Some(Value::Null) => true,
        Some(Value::String(kind)) => kind == "object",
        Some(_) => false,
    };
    if !top_level_ok || !schema.contains_key("properties") {
        return Err(SchemaError::new(
            "the top level must be an object with 'properties'",
        ));
    }
    let Some(Value::Object(properties)) = schema.get("properties") else {
        return Err(SchemaError::new("'properties' must be a non-empty object"));
    };
    if properties.is_empty() {
        return Err(SchemaError::new("'properties' must be a non-empty object"));
    }
    if properties.len() > MAX_PROPERTIES {
        return Err(SchemaError::new(format!(
            "{} properties exceeds MAX_PROPERTIES={MAX_PROPERTIES}",
            properties.len()
        )));
    }
    let mut fields = Vec::with_capacity(properties.len());
    for (name, prop) in properties {
        fields.push(field(&format!("properties.{name}"), name, prop)?);
    }
    Ok(fields)
}

/// `questions_from_json_schema`: the questions a predictor receives.
pub fn questions_from_json_schema(schema: &Value) -> Result<Map<String, Value>, SchemaError> {
    Ok(plan_from_json_schema(schema)?
        .into_iter()
        .map(|planned| (planned.name, Value::Object(planned.question)))
        .collect())
}

/// `questions_from_pydantic`: unsupported here, and explicit about it.
pub fn questions_from_pydantic(_model: &Value) -> Result<Map<String, Value>, SchemaError> {
    Err(SchemaError::pydantic_unsupported())
}

/// `_schema_of`: accept a JSON schema; anything else is a typed error.
pub fn schema_of(model: &Value) -> Result<Value, SchemaError> {
    if model.is_object() {
        Ok(model.clone())
    } else {
        Err(SchemaError::new(format!(
            "expected a JSON schema object, got {}",
            type_name(model)
        )))
    }
}

fn as_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    }
}

fn answer_object<'a>(name: &str, answer: &'a Value) -> Result<&'a Map<String, Value>, SchemaError> {
    match answer {
        Value::Object(object) => Ok(object),
        other => Err(SchemaError::new(format!(
            "answer for `{name}` must be an object, got {}",
            type_name(other)
        ))),
    }
}

/// `_project`: map Laya answers onto schema values (choice value, integer level, boolean).
pub fn project_answers(
    answers: &Map<String, Value>,
    fields: &[Field],
) -> Result<Map<String, Value>, SchemaError> {
    let mut values = Map::new();
    for planned in fields {
        // `_project` skips a field the predictor did not answer.
        let Some(answer) = answers.get(&planned.name) else {
            continue;
        };
        let answer = answer_object(&planned.name, answer)?;
        match planned.kind {
            FieldKind::Noul => {
                let probability = as_number(answer.get("noul")).unwrap_or(0.0);
                values.insert(planned.name.clone(), Value::Bool(probability >= 0.5));
            }
            FieldKind::Score => {
                let minimum = planned.minimum.unwrap_or(0);
                let probabilities = match answer.get("probabilities") {
                    Some(Value::Object(probabilities)) => probabilities.clone(),
                    Some(Value::Null) | None => Map::new(),
                    Some(other) => {
                        return Err(SchemaError::new(format!(
                            "`probabilities` for `{}` must be an object, got {}",
                            planned.name,
                            type_name(other)
                        )));
                    }
                };
                let index = if probabilities.is_empty() {
                    let score = as_number(answer.get("score")).unwrap_or(0.0);
                    round_half_even(score) as i64 - minimum
                } else {
                    argmax_by_string_key(&probabilities)
                };
                values.insert(planned.name.clone(), Value::from(minimum + index));
            }
            FieldKind::Choice => {
                let label = str_value(answer.get("choice").unwrap_or(&Value::Null));
                let value = planned
                    .options
                    .iter()
                    .find(|(candidate, _)| *candidate == label)
                    .map(|(_, value)| value.clone())
                    .unwrap_or(Value::String(label));
                values.insert(planned.name.clone(), value);
            }
        }
    }
    Ok(values)
}

fn argmax_by_string_key(probabilities: &Map<String, Value>) -> i64 {
    let mut best = 0_i64;
    let mut best_value = f64::NEG_INFINITY;
    for index in 0..probabilities.len() as i64 {
        let key = index.to_string();
        let weight = probabilities
            .get(&key)
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if index == 0 || weight > best_value {
            best = index;
            best_value = weight;
        }
    }
    best
}

/// `answers_to_json`: plan the schema, then project the answers.
pub fn answers_to_json(
    schema: &Value,
    answers: &Map<String, Value>,
) -> Result<Map<String, Value>, SchemaError> {
    project_answers(answers, &plan_from_json_schema(schema)?)
}

/// `_details`: per-field confidence and probabilities, plus the projected values.
pub fn details(
    values: &Map<String, Value>,
    answers: &Map<String, Value>,
) -> Result<DecisionResult, SchemaError> {
    let mut confidence = Map::new();
    let mut probabilities = Map::new();
    for (name, answer) in answers {
        let answer = answer_object(name, answer)?;
        let value = as_number(answer.get("confidence")).unwrap_or(0.0);
        confidence.insert(name.clone(), Value::from(value));
        if answer.get("type").and_then(Value::as_str) == Some("noul") {
            let probability = as_number(answer.get("noul")).unwrap_or(0.0);
            probabilities.insert(
                name.clone(),
                json!({"false": round4(1.0 - probability), "true": round4(probability)}),
            );
        } else {
            let block = match answer.get("probabilities") {
                Some(Value::Object(map)) => map.clone(),
                Some(Value::Null) | None => Map::new(),
                Some(other) => {
                    return Err(SchemaError::new(format!(
                        "`probabilities` for `{name}` must be an object, got {}",
                        type_name(other)
                    )));
                }
            };
            probabilities.insert(name.clone(), Value::Object(block));
        }
    }
    Ok(DecisionResult {
        values: values.clone(),
        confidence,
        probabilities,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => panic!("expected an object"),
        }
    }

    #[test]
    fn enum_becomes_a_choice_and_projects_back() {
        let schema = json!({
            "type": "object",
            "properties": {"tier": {"type": "string", "enum": ["free", "pro"]}},
        });
        let fields = plan_from_json_schema(&schema).unwrap();
        assert_eq!(fields[0].kind, FieldKind::Choice);
        let answers = map(json!({"tier": {"choice": "pro", "confidence": 0.9}}));
        let values = answers_to_json(&schema, &answers).unwrap();
        assert_eq!(values["tier"], json!("pro"));
    }

    #[test]
    fn score_projection_uses_the_level_histogram() {
        let schema = json!({
            "type": "object",
            "properties": {"urgency": {"type": "integer", "minimum": 2, "maximum": 4}},
        });
        let answers = map(json!({"urgency": {"probabilities": {"0": 0.1, "1": 0.2, "2": 0.7}}}));
        let values = answers_to_json(&schema, &answers).unwrap();
        assert_eq!(values["urgency"], json!(4));
    }

    #[test]
    fn free_strings_are_rejected_with_a_path() {
        let schema = json!({"type": "object", "properties": {"name": {"type": "string"}}});
        let error = plan_from_json_schema(&schema).unwrap_err();
        assert_eq!(
            error.message,
            "properties.name: a free string cannot be a fixed option set; use 'enum' or a boolean"
        );
    }

    #[test]
    fn pydantic_is_an_explicit_error() {
        let error = questions_from_pydantic(&json!({"title": "Model"})).unwrap_err();
        assert!(error.message.contains("pydantic"));
    }

    #[test]
    fn details_round_to_four_places() {
        let answers =
            map(json!({"jailbreak": {"type": "noul", "noul": 0.33333, "confidence": 0.5}}));
        let result = details(&Map::new(), &answers).unwrap();
        assert_eq!(
            result.probabilities["jailbreak"],
            json!({"false": 0.6667, "true": 0.3333})
        );
    }
}
