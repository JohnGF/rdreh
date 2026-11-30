//! `LAYA_MCP_SURFACE=meta`: a tools block that never changes, with downstream
//! tools reached through rdr_search_tools / rdr_describe_tool / rdr_call_tool
//! under the same gates as a direct tools/call.
//!
//! Only `cloud` (static catalog, no child process) is in the ceiling, so these
//! tests never spawn a downstream server.

use rdr_mcp::{Hub, McpGateway, SessionConfig};
use serde_json::{Value, json};

async fn rpc(gw: &McpGateway, id: u64, method: &str, params: Value) -> Value {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    serde_json::from_str(&gw.handle_line(&req.to_string()).await.unwrap()).unwrap()
}

async fn call(gw: &McpGateway, id: u64, name: &str, arguments: Value) -> Value {
    rpc(gw, id, "tools/call", json!({ "name": name, "arguments": arguments })).await
}

fn text(resp: &Value) -> String {
    resp["result"]["content"][0]["text"]
        .as_str()
        .or(resp["error"]["message"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn meta_surface_is_fixed_and_gated() {
    // SAFETY: the only test in this binary; env is set before the gateway runs.
    unsafe {
        std::env::set_var("LAYA_MCP_SURFACE", "meta");
        std::env::remove_var("LAYA_MCP_PROFILE");
        std::env::set_var("LAYA_MCP_CATEGORIES", "core,cloud");
        std::env::set_var("LAYA_ACTIVE_PROMPT", "/nonexistent/rdr_prompt");
        std::env::set_var("LAYA_MCP_CLIENT_LOG", "/dev/null");
    }
    let gw = McpGateway::new();

    // The list is the same before and after categories change, byte for byte.
    let before = rpc(&gw, 1, "tools/list", json!({})).await["result"]["tools"].to_string();
    let names: Vec<String> = serde_json::from_str::<Vec<Value>>(&before)
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for want in ["rdr_search_tools", "rdr_describe_tool", "rdr_call_tool", "rdr_filter_tools"] {
        assert!(names.iter().any(|n| n == want), "{want} missing from {names:?}");
    }
    assert!(!names.iter().any(|n| n == "rdr_dispatch" || n == "cloud_aws"), "meta list leaked rotating tools: {names:?}");
    call(&gw, 2, "rdr_filter_tools", json!({ "categories": ["cloud"] })).await;
    let after = rpc(&gw, 3, "tools/list", json!({})).await["result"]["tools"].to_string();
    assert_eq!(before, after, "meta tools block changed after rdr_filter_tools");

    // Search finds static catalog tools, deterministically.
    let hits = text(&call(&gw, 4, "rdr_search_tools", json!({ "query": "aws s3 cli" })).await);
    assert!(hits.contains("cloud_aws"), "search missed cloud_aws: {hits}");
    let again = text(&call(&gw, 5, "rdr_search_tools", json!({ "query": "aws s3 cli" })).await);
    assert_eq!(hits, again);

    // Describe returns the schema; unknown names are an error, not a guess.
    let desc = text(&call(&gw, 6, "rdr_describe_tool", json!({ "name": "cloud_aws" })).await);
    assert!(desc.contains("inputSchema"), "{desc}");
    let missing = call(&gw, 7, "rdr_describe_tool", json!({ "name": "no_such_tool" })).await;
    assert_eq!(missing["result"]["isError"], true, "{missing}");

    // rdr_call_tool takes the normal tools/call path, gates included.
    let status = call(&gw, 8, "rdr_call_tool", json!({ "name": "rdr_status", "arguments": {} })).await;
    assert!(text(&status).contains("Laya Unified MCP Gateway"), "{status}");
    let refused = call(&gw, 9, "rdr_call_tool", json!({ "name": "delete_track", "arguments": {} })).await;
    assert!(refused["error"].is_object(), "a KiCad tool outside the ceiling ran via rdr_call_tool: {refused}");
    let nested = call(&gw, 10, "rdr_call_tool", json!({ "name": "rdr_call_tool", "arguments": {} })).await;
    assert!(text(&nested).contains("cannot call itself"), "{nested}");
    video_tool_is_discoverable_and_respects_the_profile_ceiling().await;
}

async fn video_tool_is_discoverable_and_respects_the_profile_ceiling() {
    let hub = Hub::new();
    let session = |profile: &str| {
        McpGateway::session(
            hub.clone(),
            SessionConfig {
                profile: Some(profile.to_string()),
                prompt_path: "/nonexistent/rdr_video.prompt".to_string(),
                meta: true,
                ..SessionConfig::default()
            },
            None,
        )
    };
    let video = session("video");
    let core = session("core");
    let search_args = json!({ "query": "hyperframes", "category": "video" });
    assert!(text(&call(&video, 1, "rdr_search_tools", search_args.clone()).await)
        .contains("render_html_video"));
    assert!(!text(&call(&core, 2, "rdr_search_tools", search_args).await)
        .contains("render_html_video"));

    let args = json!({
        "name": "render_html_video",
        "arguments": { "composition_path": "relative.html", "output_path": "/tmp/video.mp4" }
    });
    let refused = call(&core, 3, "rdr_call_tool", args.clone()).await;
    assert_eq!(refused["error"]["code"], -32601);
    let invalid = call(&video, 4, "rdr_call_tool", args).await;
    assert_eq!(invalid["result"]["isError"], true);
    assert!(text(&invalid).contains("composition_path must be an absolute .html path"));
}
