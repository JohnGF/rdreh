//! Just-in-time tool injection must not bloat a client's first turn, and must
//! not churn the tool list: tool definitions sit at the top of every provider
//! prompt-cache prefix, so each change costs the next turn a full re-cache.
//!
//! Contract pinned here:
//! * `full`/`auto` start at `core`, not at the whole ceiling.
//! * `kicad_edit` is never implied; only an explicit request enables it.
//! * the runtime category set only grows, in a stable order, until `reset`.
//! * `notifications/tools/list_changed` is sent only when the set changes.

use rdr_mcp::McpGateway;
use serde_json::{Value, json};
use tokio::sync::mpsc;

// Env vars are process-global, so the whole suite is one sequential test.
fn set_kv(k: &str, v: &str) {
    // SAFETY: single test in this binary; no concurrent env readers.
    unsafe { std::env::set_var(k, v) }
}

fn unset_kv(k: &str) {
    // SAFETY: see set_kv.
    unsafe { std::env::remove_var(k) }
}

async fn call(gw: &McpGateway, name: &str, args: Value) -> Value {
    let line = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": args }
    })
    .to_string();
    serde_json::from_str(&gw.handle_line(&line).await.expect("response")).unwrap()
}

fn cats(resp: &Value) -> Vec<String> {
    resp["result"]["categories"]
        .as_array()
        .expect("categories")
        .iter()
        .map(|c| c.as_str().unwrap().to_string())
        .collect()
}

fn notified(rx: &mut mpsc::Receiver<String>) -> usize {
    let mut n = 0;
    while let Ok(msg) = rx.try_recv() {
        assert!(msg.contains("notifications/tools/list_changed"));
        n += 1;
    }
    n
}

#[tokio::test]
async fn jit_categories_start_small_grow_only_and_notify_on_change() {
    unset_kv("LAYA_MCP_CATEGORIES");
    unset_kv("LAYA_MCP_DYNAMIC");
    // No stale prompt file may choose categories.
    set_kv("LAYA_ACTIVE_PROMPT", "/nonexistent/rdr_test.prompt");

    for profile in ["full", "auto"] {
        set_kv("LAYA_MCP_PROFILE", profile);
        let gw = McpGateway::new();
        assert_eq!(gw.resolve_active_categories(None).await, vec!["core"], "{profile}: cold start is core only");
        assert_eq!(
            gw.resolve_active_categories(Some("rename this variable")).await,
            vec!["core"],
            "{profile}: a prompt without domain words must not fall back to the whole ceiling"
        );
        let pcb = gw.resolve_active_categories(Some("audit this pcb for drc")).await;
        assert!(pcb.contains(&"kicad".to_string()));
        assert!(!pcb.contains(&"kicad_edit".to_string()), "{profile}: kicad_edit is never implied");
    }

    set_kv("LAYA_MCP_PROFILE", "full");
    let (tx, mut rx) = mpsc::channel(32);
    let gw = McpGateway::new_with_notifier(tx);

    let a = call(&gw, "rdr_dispatch", json!({ "prompt": "route the pcb traces" })).await;
    assert_eq!(cats(&a), vec!["core", "kicad"]);
    assert_eq!(notified(&mut rx), 1);

    // Same categories again: no tool-list change, no notification.
    call(&gw, "rdr_dispatch", json!({ "prompt": "check the pcb drc" })).await;
    assert_eq!(notified(&mut rx), 0, "no list_changed without a change");

    // A new topic adds; the earlier category stays.
    let b = call(&gw, "rdr_dispatch", json!({ "prompt": "draft a linkedin post" })).await;
    assert_eq!(cats(&b), vec!["core", "kicad", "marketing"], "grow-only, stable order");
    assert_eq!(notified(&mut rx), 1);
    assert_eq!(
        gw.resolve_active_categories(None).await,
        vec!["core", "kicad", "marketing"],
        "a prompt-less tools/list keeps the grown set"
    );

    // Explicit-only categories need an explicit request and a parent in the ceiling.
    let c = call(&gw, "rdr_dispatch", json!({ "prompt": "kicad_edit autoroute" })).await;
    assert!(!cats(&c).contains(&"kicad_edit".to_string()));
    let d = call(&gw, "rdr_filter_tools", json!({ "categories": ["kicad_edit", "bogus"] })).await;
    assert_eq!(cats(&d), vec!["core", "kicad", "kicad_edit", "marketing"], "unknown names dropped");

    // Reset replaces the set.
    let e = call(&gw, "rdr_filter_tools", json!({ "categories": ["rea"], "reset": true })).await;
    assert_eq!(cats(&e), vec!["core", "rea"]);
    notified(&mut rx);

    // A narrow profile clamps explicit requests to its ceiling.
    set_kv("LAYA_MCP_PROFILE", "media");
    let gw = McpGateway::new();
    let f = call(&gw, "rdr_filter_tools", json!({ "categories": ["kicad", "kicad_edit", "linkedin"] })).await;
    assert_eq!(cats(&f), vec!["core", "marketing"], "media ceiling holds; former name linkedin resolves to marketing");
    let g = call(&gw, "rdr_filter_tools", json!({ "categories": ["all"] })).await;
    assert_eq!(cats(&g), vec!["core", "marketing"], "`all` means the ceiling");

    unset_kv("LAYA_MCP_PROFILE");
    unset_kv("LAYA_ACTIVE_PROMPT");
}
