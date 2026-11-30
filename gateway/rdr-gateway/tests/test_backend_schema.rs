//! Per-backend outbound JSON-Schema sanitisation.
//!
//! DeepSeek V3/R1 return HTTP 400 for regex keywords in tool schemas:
//!   Invalid schema for function 'Artifact': "^[^\\0]*$" is not a "regex"
//! These tests assert those keywords are dropped for DeepSeek backends and left
//! byte-identical everywhere else.

use axum::http::HeaderMap;
use rdr_gateway::providers::BackendTarget;
use rdr_gateway::routing::sanitize_payload;
use serde_json::{Value, json};

const BAD_REGEX: &str = "^[^\\0]*$";

fn backend(provider: &str, url: &str) -> BackendTarget {
    BackendTarget {
        name: "test backend".into(),
        provider: provider.into(),
        url: url.into(),
        model: "test-model".into(),
        headers: HeaderMap::new(),
    }
}

fn deepseek_backend() -> BackendTarget {
    backend("DeepSeek", "https://api.deepseek.com/chat/completions")
}

fn openai_backend() -> BackendTarget {
    backend("OpenAI Direct", "https://api.openai.com/v1/chat/completions")
}

fn send(body: Value, backend: &BackendTarget) -> Value {
    sanitize_payload(backend, body)
}

/// Tool with a nested `pattern` inside `properties.x`, one inside an `items`
/// subschema, and a top-level `pattern` on `parameters`.
fn artifact_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "Artifact",
            "description": "manage artifacts",
            "parameters": {
                "type": "object",
                "pattern": BAD_REGEX,
                "properties": {
                    "x": {
                        "type": "string",
                        "pattern": BAD_REGEX,
                        "description": "an x",
                        "minLength": 1
                    },
                    "list": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "patternProperties": { "^a": { "type": "string" } },
                            "properties": {
                                "name": { "type": "string" }
                            }
                        }
                    }
                },
                "required": ["x"]
            }
        }
    })
}

#[test]
fn deepseek_strips_nested_and_top_level_pattern() {
    let body = json!({
        "model": "client-model",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [artifact_tool()]
    });
    let out = send(body, &deepseek_backend());
    let params = &out["tools"][0]["function"]["parameters"];

    // Top-level pattern removed, siblings preserved.
    assert!(params.get("pattern").is_none(), "top-level pattern: {params}");
    assert_eq!(params["type"], json!("object"));
    assert_eq!(params["required"], json!(["x"]));

    // Nested pattern in properties.x removed, siblings preserved.
    let x = &params["properties"]["x"];
    assert!(x.get("pattern").is_none(), "properties.x pattern: {x}");
    assert_eq!(x["type"], json!("string"));
    assert_eq!(x["description"], json!("an x"));
    assert_eq!(x["minLength"], json!(1));

    // patternProperties inside items removed.
    let items = &params["properties"]["list"]["items"];
    assert!(
        items.get("patternProperties").is_none(),
        "items patternProperties: {items}"
    );
    assert_eq!(items["type"], json!("object"));
    assert_eq!(items["properties"]["name"]["type"], json!("string"));

    // Tool metadata untouched.
    assert_eq!(out["tools"][0]["function"]["name"], json!("Artifact"));
    assert_eq!(out["tools"][0]["type"], json!("function"));
}

#[test]
fn openai_preserves_pattern_unchanged() {
    let body = json!({
        "model": "client-model",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [artifact_tool()]
    });
    let out = send(body.clone(), &openai_backend());
    assert_eq!(out["tools"], body["tools"]);
    assert_eq!(out["tools"][0]["function"], body["tools"][0]["function"]);
}

#[test]
fn body_without_tools_is_unchanged() {
    let body = json!({
        "model": "client-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let out = send(body, &deepseek_backend());
    assert!(out.get("tools").is_none());
    assert_eq!(out["messages"], json!([{"role": "user", "content": "hi"}]));
    assert_eq!(out["model"], json!("test-model"));
}

#[test]
fn tool_without_parameters_is_unchanged() {
    let body = json!({
        "model": "client-model",
        "messages": [],
        "tools": [{"type": "function", "function": {"name": "NoArgs"}}]
    });
    let out = send(body.clone(), &deepseek_backend());
    assert_eq!(out["tools"], body["tools"]);
}

#[test]
fn top_level_parameters_pattern_removed() {
    let body = json!({
        "model": "client-model",
        "messages": [],
        "tools": [{
            "type": "function",
            "function": {
                "name": "Simple",
                "parameters": {
                    "type": "object",
                    "pattern": BAD_REGEX,
                    "properties": {"a": {"type": "string"}}
                }
            }
        }]
    });
    let out = send(body, &deepseek_backend());
    let params = &out["tools"][0]["function"]["parameters"];
    assert!(params.get("pattern").is_none());
    assert_eq!(params["properties"]["a"]["type"], json!("string"));
}

#[test]
fn openai_and_openrouter_receive_no_stripping_even_for_deepseek_model() {
    // Provider label wins over model name: routing a DeepSeek model through
    // OpenRouter must not mutate the schema.
    let openrouter = backend("OpenRouter", "https://openrouter.ai/api/v1/chat/completions");
    let body = json!({
        "model": "deepseek/deepseek-chat",
        "messages": [],
        "tools": [artifact_tool()]
    });
    let out = send(body.clone(), &openrouter);
    assert_eq!(out["tools"], body["tools"]);
}

#[test]
fn deepseek_stripping_preserves_sibling_key_order() {
    // serde_json's preserve_order map uses swap_remove on Map::remove, which would
    // reorder siblings. Raw string comparison guards against that regression.
    let body: Value = serde_json::from_str(
        r#"{"model":"m","messages":[],"tools":[{"type":"function","function":{
            "name":"Artifact","description":"d","parameters":{
                "description":"first","pattern":"^[^\\0]*$","type":"object",
                "properties":{"z":{"type":"string","pattern":"^a$"},"a":{"type":"number"}},
                "required":["z"]}}}]}"#,
    )
    .unwrap();
    let out = send(body, &deepseek_backend());
    assert!(!serde_json::to_string(&out).unwrap().contains("pattern"));

    // Note: rdr-gateway's Cargo.toml declares serde_json without `preserve_order`,
    // so key order is BTreeMap-sorted in this crate (the workspace `serde_json` is
    // unify-enabled for `preserve_order` via rdr-inference). The guarantee checked
    // here is that stripping does not disturb the rendered key order relative to
    // the same backend receiving a schema that never had the keyword.
    let clean: Value = serde_json::from_str(
        r#"{"model":"m","messages":[],"tools":[{"type":"function","function":{
            "name":"Artifact","description":"d","parameters":{
                "description":"first","type":"object",
                "properties":{"z":{"type":"string"},"a":{"type":"number"}},
                "required":["z"]}}}]}"#,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_string(&out).unwrap(),
        serde_json::to_string(&send(clean, &deepseek_backend())).unwrap(),
        "stripped schema must render identically to a schema that never had the keyword"
    );
}
