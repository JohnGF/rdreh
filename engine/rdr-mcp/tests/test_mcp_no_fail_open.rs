//! Regression tests pinning the absence of fabricated answers for `rdr_*`
//! decision/guardrail tools and for `kicad_board_audit`.
//!
//! History: the gateway had TWO fabricated-answer paths.
//!
//! 1. `dispatch_fallback_tool` (runs when the owning downstream server errors)
//!    returned constants for rdr_preset / rdr_predict / rdr_route /
//!    rdr_shortlist, e.g. `{"action":"allow","confidence":0.95}`.
//!
//! 2. `dispatch_builtin_tool` (runs FIRST, before any downstream server) and so
//!    shadows the real tool completely.
//!
//! Both are wrong for the same reason: a decision or safety tool must never
//! synthesise a verdict. A dead backend has to surface as an error.
//!
//! NOTE: `kicad_board_audit` was fabricated in BOTH dispatchers until
//! 2026-10-22 and has been deleted from both. Tests below assert its absence
//! rather than pinning the fabricated payload.

use rdr_mcp::McpGateway;
use rdr_mcp::gating::{filter_tools_by_prompt, get_tools_for_categories};
use serde_json::json;

/// Decision/guardrail tools that must never receive a fabricated payload from
/// either dispatcher.
const GUARDRAIL_TOOLS: [&str; 4] = [
    "rdr_preset",
    "rdr_predict",
    "rdr_route",
    "rdr_shortlist",
];

fn set_kv(k: &str, v: &str) {
    // SAFETY: test setup; env mutation happens before the gateway starts work.
    unsafe { std::env::set_var(k, v) }
}

fn unset_kv(k: &str) {
    // SAFETY: see set_kv.
    unsafe { std::env::remove_var(k) }
}

async fn gateway() -> McpGateway {
    unset_kv("LAYA_MCP_CATEGORIES");
    set_kv("LAYA_MCP_PROFILE", "core");
    McpGateway::new()
}

#[tokio::test]
async fn test_fallback_dispatch_has_no_guardrail_stubs() {
    let gw = gateway().await;
    let args = json!({ "preset": "guard", "state": {}, "questions": {} });

    for tool in GUARDRAIL_TOOLS {
        let res = gw.call_fallback_tool_for_test(tool, &args).await;
        assert!(
            res.is_none(),
            "[{tool}] fail-open stub is back in dispatch_fallback_tool: a dead \
             backend must surface as -32603, not a fabricated verdict. Got: {res:?}"
        );
    }
}

#[tokio::test]
async fn test_builtin_dispatch_never_fabricates_guardrail_verdicts() {
    let gw = gateway().await;
    // Inference is deliberately unreachable: any handled tool must say so.
    unsafe { std::env::set_var("LAYA_PY_BASE_URL", "http://127.0.0.1:9") };
    let args = json!({ "preset": "guard", "state": { "text": "--- a\n+++ b\n" }, "questions": {} });

    for tool in GUARDRAIL_TOOLS {
        let Some(res) = gw.call_builtin_tool_for_test(tool, &args).await else {
            // Not handled here: the downstream/error path applies.
            continue;
        };
        // Handled in Rust is fine; a fabricated verdict is not. The tool must
        // either produce a real decision or an explicit error envelope.
        let text = res["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            !text.contains("\"action\":\"allow\"") && !text.contains("\"action\": \"allow\""),
            "[{tool}] fail-open verdict in dispatch_builtin_tool: {res:?}"
        );
        assert!(
            !text.contains("\"confidence\":0.9") && !text.contains("\"confidence\": 0.9"),
            "[{tool}] fabricated confidence in dispatch_builtin_tool: {res:?}"
        );
        if let Some(model) = text.split("\"model\":\"").nth(1) {
            assert!(
                !model.starts_with("english\"") || text.contains("\"reason\""),
                "[{tool}] route decision without a reason: {res:?}"
            );
        }
    }
}

/// `kicad_board_audit` was a fabricated report in BOTH dispatchers: a formatted
/// string claiming "0 DRC violations found" without running any DRC. Both arms
/// were deleted on 2026-10-22. A call for the name now falls through to
/// downstream dispatch, where it either reaches a server that implements it or
/// fails as an honest -32603 error.
#[tokio::test]
async fn test_kicad_board_audit_not_fabricated_by_builtin_dispatch() {
    let gw = gateway().await;
    let args = json!({ "board_path": "/tmp/nonexistent.kicad_pcb" });
    let res = gw.call_builtin_tool_for_test("kicad_board_audit", &args).await;
    assert!(
        res.is_none(),
        "kicad_board_audit is fabricated again in dispatch_builtin_tool. That \
         dispatcher runs BEFORE downstream servers, so it shadows the real tool. \
         Got: {res:?}"
    );
}

#[tokio::test]
async fn test_kicad_board_audit_not_fabricated_by_fallback_dispatch() {
    let gw = gateway().await;
    let args = json!({ "board_path": "/tmp/nonexistent.kicad_pcb" });
    let res = gw.call_fallback_tool_for_test("kicad_board_audit", &args).await;
    assert!(
        res.is_none(),
        "kicad_board_audit is fabricated again in dispatch_fallback_tool: a \
         downstream error must surface as -32603, not a synthesized audit. \
         Got: {res:?}"
    );
}

/// No advertised tool may claim a DRC result. The only source of DRC findings is
/// the downstream KiCad server.
#[test]
fn test_no_advertised_tool_claims_drc_result() {
    for cats in [
        vec!["core".to_string(), "kicad".to_string()],
        vec!["kicad".to_string()],
        vec!["kicad".to_string(), "kicad_edit".to_string()],
        vec!["all".to_string()],
    ] {
        let tools = get_tools_for_categories(&cats);
        let serialized = tools.to_string();
        assert!(
            !serialized.contains("0 DRC violations"),
            "fabricated DRC payload advertised for categories {cats:?}"
        );
        assert!(
            !serialized.contains("kicad_board_audit"),
            "kicad_board_audit is advertised again for categories {cats:?}"
        );
    }
}

/// The advertised KiCad surface is observe-only, and edit tools appear only when
/// explicitly requested.
#[test]
fn test_kicad_observe_category_has_no_mutating_tools() {
    let observe = get_tools_for_categories(&["kicad".to_string()]).to_string();
    for mutator in ["autoroute", "route_trace", "delete_trace", "save_board", "export_gerbers"] {
        assert!(
            !observe.contains(&format!("\"{mutator}\"")),
            "{mutator} must not be advertised by the observe-only kicad category"
        );
    }
    for reader in ["run_drc", "get_drc_violations", "get_board_info", "get_nets_list"] {
        assert!(
            observe.contains(&format!("\"{reader}\"")),
            "{reader} should be advertised by the kicad category"
        );
    }

    let edit = get_tools_for_categories(&["kicad_edit".to_string()]).to_string();
    assert!(
        edit.contains("\"autoroute\""),
        "kicad_edit must advertise mutating tools"
    );

    // Never implied by the kicad keyword or by prompts.
    let cats = filter_tools_by_prompt("audit this kicad pcb and route the traces");
    assert!(
        !cats.contains(&"kicad_edit".to_string()),
        "the kicad keyword must not activate kicad_edit: {cats:?}"
    );
}
