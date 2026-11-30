//! Proves the MCP tool surface runs without a Python process.
//!
//! Three claims, each pinned by a test:
//!
//! 1. no configured downstream server is Python;
//! 2. tools that need no inference (`rdr_route`) work with the inference
//!    backend pointed at a closed port;
//! 3. tools that do need inference fail with an explicit `unavailable` error
//!    instead of a fabricated payload.
//!
//! The inference backend is deliberately unreachable (`127.0.0.1:9`). These
//! tests must never depend on a running service.

use rdr_mcp::McpGateway;
use serde_json::{Value, json};

/// A closed port. Requests fail immediately with a connection error.
const DEAD_BACKEND: &str = "http://127.0.0.1:9";

fn gateway() -> McpGateway {
    // SAFETY: tests set this before any request; every test uses the same value.
    unsafe { std::env::set_var("LAYA_PY_BASE_URL", DEAD_BACKEND) };
    // Keep the tool surface minimal and deterministic.
    unsafe { std::env::set_var("LAYA_MCP_PROFILE", "core") };
    McpGateway::new()
}

fn text(response: &Value) -> &str {
    response["content"][0]["text"].as_str().unwrap_or_default()
}

#[test]
fn no_rdr_python_child_server_is_spawned() {
    let gateway = gateway();
    let processes = gateway.downstream_processes_for_test();
    assert!(
        !processes.is_empty(),
        "expected the real downstream servers to be configured"
    );

    // External tool servers (KiCad, REA, Jules, LinkedIn) are allowed to be
    // Python; Laya's own decision surface is not. Assert on Laya specifically.
    for (id, command, args) in processes {
        let joined = format!("{command} {}", args.join(" "));
        assert!(
            !id.starts_with("rdr_"),
            "Laya Python child `{id}` is still configured: {joined}"
        );
        assert!(
            !joined.contains("laya.mcp.server") && !joined.contains("laya.mcp.cloud"),
            "downstream `{id}` still runs a Laya Python module: {joined}"
        );
        assert!(
            !command.contains("/.local/share/laya/"),
            "downstream `{id}` still points at the Laya venv: {command}"
        );
    }
}

#[tokio::test]
async fn rdr_route_works_without_inference() {
    let gateway = gateway();
    let response = gateway
        .call_builtin_tool_for_test(
            "rdr_route",
            &json!({
                "state": {"text": "The build fails on the CI runner"},
                "questions": {
                    "intent": {
                        "type": "choice",
                        "instructions": "What is the intent?",
                        "criteria": {"fix": "repair the build", "explain": "describe the failure"}
                    }
                }
            }),
        )
        .await
        .expect("rdr_route must be handled in Rust");

    assert!(
        response.get("isError").is_none(),
        "rdr_route should not need inference: {response}"
    );
    let payload = text(&response);
    assert!(
        payload.contains("\"model\""),
        "rdr_route must return a routing decision: {payload}"
    );
}

#[tokio::test]
async fn rdr_predict_fails_explicitly_without_inference() {
    let gateway = gateway();
    let response = gateway
        .call_builtin_tool_for_test(
            "rdr_predict",
            &json!({
                "state": {"text": "hello"},
                "questions": {
                    "intent": {
                        "type": "choice",
                        "instructions": "What is the intent?",
                        "criteria": {"a": "first", "b": "second"}
                    }
                }
            }),
        )
        .await
        .expect("rdr_predict must be handled in Rust");

    assert_eq!(
        response["isError"], true,
        "missing inference must be an error, got: {response}"
    );
    assert_eq!(
        response["error"]["code"], "unavailable",
        "expected the stable unavailable code: {response}"
    );
    assert!(
        !text(&response).contains("\"answers\""),
        "no answers may be fabricated: {response}"
    );
}

#[tokio::test]
async fn rdr_preset_fails_explicitly_without_inference() {
    let gateway = gateway();
    let response = gateway
        .call_builtin_tool_for_test(
            "rdr_preset",
            &json!({"preset": "guard", "state": {"diff": "--- a\n+++ b\n"}}),
        )
        .await
        .expect("rdr_preset must be handled in Rust");

    assert_eq!(response["isError"], true, "got: {response}");
    assert_eq!(response["error"]["code"], "unavailable", "got: {response}");
    assert!(
        !text(&response).contains("\"allow\""),
        "a safety preset must never default to allow: {response}"
    );
}

#[tokio::test]
async fn rdr_shortlist_refuses_without_an_embedder() {
    let gateway = gateway();
    let response = gateway
        .call_builtin_tool_for_test(
            "rdr_shortlist",
            &json!({"state": {"text": "pick one"}, "questions": {}, "criteria": {"a": "x"}}),
        )
        .await
        .expect("rdr_shortlist must be handled in Rust");

    assert_eq!(response["isError"], true, "got: {response}");
    assert_eq!(response["error"]["code"], "unavailable", "got: {response}");
}

#[tokio::test]
async fn rdr_status_reports_no_python_downstream() {
    let gateway = gateway();
    let response = gateway
        .call_builtin_tool_for_test("rdr_status", &json!({}))
        .await
        .expect("rdr_status must be handled in Rust");

    let report = text(&response);
    assert!(report.contains("Built-in"), "got: {report}");
    assert!(
        !report.contains("rdr_core"),
        "status still advertises the removed Python child: {report}"
    );
}
