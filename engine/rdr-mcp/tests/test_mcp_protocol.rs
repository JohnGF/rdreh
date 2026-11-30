//! MCP protocol correctness at both ends of the multiplexer.
//!
//! Client side: version negotiation, `-32601` for undeclared methods, silence
//! for notifications. Child side: a child's `tools/list_changed` invalidates
//! its cached tool list, and a child's request for a capability the gateway
//! does not offer (sampling) is refused instead of left hanging.

use rdr_mcp::{ChildMcpClient, ChildServerConfig, McpGateway};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::mpsc;

async fn rpc(gw: &McpGateway, msg: Value) -> Option<Value> {
    gw.handle_line(&msg.to_string()).await.map(|s| serde_json::from_str(&s).unwrap())
}

fn scratch(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("rdr_mcp_test_{}_{}", std::process::id(), name))
}

#[tokio::test]
async fn client_side_protocol() {
    let log = scratch("clients.jsonl");
    // SAFETY: the only env var this test binary touches, set before any reads.
    unsafe { std::env::set_var("LAYA_MCP_CLIENT_LOG", &log) };
    let gw = McpGateway::new();

    let init = |id: u64, version: &str| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "initialize",
            "params": {
                "protocolVersion": version,
                "capabilities": { "sampling": {}, "roots": { "listChanged": true } },
                "clientInfo": { "name": "test-client", "version": "9" }
            }
        })
    };
    let r = rpc(&gw, init(1, "2025-06-18")).await.unwrap();
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18", "supported version is echoed");
    assert_eq!(r["result"]["capabilities"]["tools"]["listChanged"], true);
    let r = rpc(&gw, init(2, "1999-01-01")).await.unwrap();
    assert_eq!(r["result"]["protocolVersion"], "2024-11-05", "unknown version falls back");

    let logged = std::fs::read_to_string(&log).unwrap();
    let first: Value = serde_json::from_str(logged.lines().next().unwrap()).unwrap();
    assert_eq!(first["client_info"]["name"], "test-client");
    assert!(first["capabilities"]["sampling"].is_object(), "client capabilities are recorded");
    let _ = std::fs::remove_file(&log);

    for method in ["resources/list", "prompts/list", "completion/complete"] {
        let r = rpc(&gw, json!({ "jsonrpc": "2.0", "id": 3, "method": method })).await.unwrap();
        assert_eq!(r["error"]["code"], -32601, "{method} is not declared, so it is not found");
    }
    let r = rpc(&gw, json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" })).await.unwrap();
    assert_eq!(r["result"], json!({}));
    for method in ["notifications/cancelled", "notifications/roots/list_changed", "made/up"] {
        let r = rpc(&gw, json!({ "jsonrpc": "2.0", "method": method, "params": {} })).await;
        assert!(r.is_none(), "{method} without an id is a notification and gets no reply");
    }
}

/// A child that lists `fake_v1`, then announces a change and lists `fake_v2`.
/// Right after the handshake it asks the gateway for sampling and writes the
/// gateway's answer to `$REPLY_FILE`.
const FAKE_CHILD: &str = r#"
n=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\("[^"]*"\|[0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fake","version":"0"}}}\n' "$id" ;;
    *'"method":"notifications/initialized"'*)
      printf '{"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage","params":{"messages":[],"maxTokens":1}}\n' ;;
    *'"method":"tools/list"'*)
      n=$((n+1))
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"fake_v%s","inputSchema":{"type":"object"}}]}}\n' "$id" "$n"
      if [ "$n" = 1 ]; then printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'; fi ;;
    *'"id":"s1"'*)
      printf '%s\n' "$line" > "$REPLY_FILE" ;;
  esac
done
"#;

fn names(tools: &[Value]) -> Vec<&str> {
    tools.iter().filter_map(|t| t["name"].as_str()).collect()
}

#[tokio::test]
async fn child_tool_changes_invalidate_the_cache_and_child_requests_are_refused() {
    let reply = scratch("sampling_reply.json");
    let _ = std::fs::remove_file(&reply);
    let child = ChildMcpClient::new(ChildServerConfig {
        id: "fake".into(),
        category: "fake".into(),
        command: "sh".into(),
        args: vec!["-c".into(), FAKE_CHILD.into()],
        env: vec![("REPLY_FILE".into(), reply.to_string_lossy().into_owned())],
    });
    let (tx, mut rx) = mpsc::channel(4);
    child.set_tools_changed(tx);

    assert_eq!(names(&child.fetch_tools().await.unwrap()), vec!["fake_v1"]);
    let changed = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("list_changed relayed");
    assert_eq!(changed.as_deref(), Some("fake"));
    assert_eq!(
        names(&child.fetch_tools().await.unwrap()),
        vec!["fake_v2"],
        "the cached tools/list must be dropped on list_changed"
    );

    let mut answer = None;
    for _ in 0..50 {
        if let Ok(s) = std::fs::read_to_string(&reply) {
            answer = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let answer: Value = serde_json::from_str(answer.expect("gateway answered the child's sampling request").trim()).unwrap();
    assert_eq!(answer["id"], "s1");
    assert_eq!(answer["error"]["code"], -32601);
    let _ = std::fs::remove_file(&reply);
}
