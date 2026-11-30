//! `tools/call` must honour the same gates as `tools/list`.
//!
//! History: the call path resolved unknown names by scanning every downstream
//! server, regardless of category, so a mutating KiCad tool was callable
//! without `kicad_edit` ever being enabled, as long as the model guessed its
//! name. And when REA was down, `open_binary` / `procedure_pseudo_code`
//! returned a made-up binary summary and empty pseudocode as if they were real.

use rdr_mcp::McpGateway;
use serde_json::{Value, json};

#[tokio::test]
async fn unadvertised_mutating_kicad_tool_is_refused_before_spawning() {
    // SAFETY: the only test in this binary that touches the environment.
    unsafe {
        std::env::remove_var("LAYA_MCP_PROFILE");
        std::env::set_var("LAYA_MCP_CATEGORIES", "core,kicad");
        std::env::set_var("LAYA_ACTIVE_PROMPT", "/nonexistent/rdr_prompt");
    }
    let gw = McpGateway::new();
    let req = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": "delete_track", "arguments": { "uuid": "x" } }
    });
    let resp: Value = serde_json::from_str(&gw.handle_line(&req.to_string()).await.unwrap()).unwrap();
    let msg = resp["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("not enabled"),
        "a mutating KiCad tool ran without kicad_edit: {resp}"
    );
}

#[tokio::test]
async fn rea_fallbacks_do_not_fabricate_results() {
    let gw = McpGateway::new();
    for tool in ["open_binary", "rea_analyze_binary", "procedure_pseudo_code", "decompile_function"] {
        let res = gw
            .call_fallback_tool_for_test(tool, &json!({ "path": "/bin/ls", "name": "main" }))
            .await;
        assert!(res.is_none(), "[{tool}] fallback fabricated a result: {res:?}");
    }
}
