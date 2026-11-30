//! CPython compatibility helpers shared by the ports of `laya/shortlist.py` and
//! `laya/structured.py`.
//!
//! The Python oracles build prompt text with `json.dumps(..., ensure_ascii=False)`, format
//! error messages with `%s`/`%r`, and round with `round(x, 4)`. Byte-identical prompt text is
//! what makes the shortlist parity fixtures meaningful, so those behaviours are reproduced
//! here instead of being approximated at each call site.
//!
//! Two differences are deliberate and documented where they matter:
//!
//! * JSON objects are emitted in `serde_json`'s sorted key order. Python preserves insertion
//!   order, so callers must feed object-ordered data (states, criteria maps) already sorted
//!   when the exact text matters.
//! * `repr` of a container is used only inside "unsupported input" messages, never as an
//!   oracle, so its key order is not part of any parity assertion.

use serde_json::Value;

/// Python's `type(value).__name__` for the value shapes JSON can carry.
pub(crate) fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) => {
            if number.is_f64() {
                "float"
            } else {
                "int"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python truthiness for JSON values.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|float| float != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Shortest round-trip `repr(float)` for the magnitudes that appear in prompts.
///
/// Rust and CPython agree on the digits; Rust omits the trailing `.0` and the exponent sign.
fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let rendered = format!("{value}");
    if rendered.contains('.') || rendered.contains('e') {
        return rendered;
    }
    format!("{rendered}.0")
}

/// Python's `str(value)`.
pub(crate) fn str_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => repr(other),
    }
}

fn quoted(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python's `repr(value)`.
pub(crate) fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => integer.to_string(),
            None => float_repr(number.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(text) => quoted(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(key, item)| format!("{}: {}", quoted(key), repr(item)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// `json.dumps(value, ensure_ascii=False)` with CPython's default separators `", "` / `": "`.
pub(crate) fn json_dumps(value: &Value) -> String {
    match value {
        Value::String(text) => crate::pycompat::json_string(text),
        other => json_dumps_inner(other),
    }
}

fn json_dumps_inner(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(number) => match number.as_i64() {
            Some(integer) => integer.to_string(),
            None => float_repr(number.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(text) => json_string(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(json_dumps_inner).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(key, item)| format!("{}: {}", json_string(key), json_dumps_inner(item)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// The JSON string escaping `json.dumps` uses with `ensure_ascii=False`.
pub(crate) fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Python's `==` for the scalar values JSON can carry.
///
/// Membership tests (`label in seen`) use it, so `1`, `1.0` and `true` are the same label in
/// Python and must be the same label here.
pub(crate) fn eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| eq(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| eq(value, other)))
        }
        _ => match (as_py_number(left), as_py_number(right)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
    }
}

/// Python numbers: `bool` is an `int` subtype, so `true == 1`.
fn as_py_number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

/// Python's `round(value, 4)`.
pub(crate) fn round4(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.4}").parse::<f64>().unwrap_or(value)
}

/// Python's `int(round(value))` (ties to even).
pub(crate) fn round_half_even(value: f64) -> f64 {
    value.round_ties_even()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_dumps_matches_python_separators() {
        let value = json!({"a": 1, "b": [1, 2], "c": "x"});
        assert_eq!(
            json_dumps(&value),
            "{\"a\": 1, \"b\": [1, 2], \"c\": \"x\"}"
        );
        assert_eq!(json_dumps(&json!("plain")), "\"plain\"");
        assert_eq!(json_dumps(&json!(1.5)), "1.5");
        assert_eq!(json_dumps(&json!(3.0)), "3.0");
        assert_eq!(json_dumps(&json!(null)), "null");
    }

    #[test]
    fn repr_and_str_follow_python() {
        assert_eq!(repr(&json!("a")), "'a'");
        assert_eq!(repr(&json!("it's")), "\"it's\"");
        assert_eq!(repr(&json!(true)), "True");
        assert_eq!(repr(&json!(null)), "None");
        assert_eq!(str_value(&json!(2.5)), "2.5");
        assert_eq!(repr(&json!({"a": 1})), "{'a': 1}");
    }

    #[test]
    fn rounding_is_half_to_even() {
        assert_eq!(round4(0.12345), 0.1235);
        assert_eq!(round4(0.5), 0.5);
        assert_eq!(round_half_even(2.5), 2.0);
        assert_eq!(round_half_even(3.5), 4.0);
    }
}
