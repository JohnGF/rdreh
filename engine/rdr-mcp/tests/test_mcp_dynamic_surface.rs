//! Dynamic mode grows categories from the prompt channel, but the agent keeps
//! `rdr_filter_tools` as a fallback for prompts no keyword matched (and for
//! clients whose prompt channel has no writer). `rdr_dispatch` stays hidden.

use rdr_mcp::McpGateway;
use serde_json::{Value, json};

async fn send(gw: &McpGateway, method: &str, params: Value) -> Value {
    let line = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    serde_json::from_str(&gw.handle_line(&line).await.expect("response")).unwrap()
}

async fn tool_names(gw: &McpGateway) -> Vec<String> {
    send(gw, "tools/list", json!({})).await["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn dynamic_mode_keeps_filter_tools_and_hides_dispatch() {
    // SAFETY: the only test in this binary; no concurrent env readers.
    unsafe {
        std::env::remove_var("LAYA_MCP_CATEGORIES");
        std::env::set_var("LAYA_MCP_PROFILE", "full");
        std::env::set_var("LAYA_MCP_DYNAMIC", "1");
        std::env::set_var("LAYA_ACTIVE_PROMPT", "/nonexistent/rdr_dynamic_test.prompt");
    }
    let gw = McpGateway::new();

    let names = tool_names(&gw).await;
    assert!(names.iter().any(|n| n == "rdr_filter_tools"), "dynamic mode must keep rdr_filter_tools: {names:?}");
    assert!(!names.iter().any(|n| n == "rdr_dispatch"), "dynamic mode must hide rdr_dispatch: {names:?}");
    assert!(!names.iter().any(|n| n == "rdr_route"), "dynamic mode must hide rdr_route: {names:?}");
    assert!(!names.iter().any(|n| n == "open_binary"), "rea must not be active before it is requested");

    let resp = send(&gw, "tools/call", json!({ "name": "rdr_filter_tools", "arguments": { "categories": ["rea"] } })).await;
    assert_eq!(resp["result"]["categories"], json!(["core", "rea"]));
    assert!(tool_names(&gw).await.iter().any(|n| n == "open_binary"), "rea tools must appear after rdr_filter_tools");
}
