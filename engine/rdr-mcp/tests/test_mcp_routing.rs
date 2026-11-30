use rdr_mcp::McpGateway;
use rdr_mcp::gating::{filter_tools_by_prompt, get_tools_for_categories};
use serde_json::json;
use tokio::sync::mpsc;

#[test]
fn test_mcp_routing_suites() {
    // 1. Jules / DevOps prompt
    let p1 = "Use Jules to create deploy workflows for Painter-webapp";
    let cats1 = filter_tools_by_prompt(p1);
    assert!(cats1.contains(&"jules".to_string()), "Should detect jules category");
    let tools1 = get_tools_for_categories(&cats1);
    let json_str = serde_json::to_string(&tools1).unwrap();
    assert!(json_str.contains("jules_create_session"), "Should expose jules tool");

    // 2. KiCad / PCB prompt
    let p2 = "Review the PCB board layout and check DRC rules on robotdetection.kicad_pcb";
    let cats2 = filter_tools_by_prompt(p2);
    assert!(cats2.contains(&"kicad".to_string()), "Should detect kicad category");
    let tools2 = get_tools_for_categories(&cats2);
    let json_str2 = serde_json::to_string(&tools2).unwrap();
    assert!(json_str2.contains("\"run_drc\""), "Should expose observe-only kicad tools");
    assert!(json_str2.contains("\"get_board_info\""), "Should expose observe-only kicad tools");
    assert!(json_str2.contains("search_jlcpcb_parts"), "Should expose JLCPCB parts search");
    assert!(!json_str2.contains("kicad_board_audit"), "Fabricated kicad_board_audit must not be advertised");
    assert!(!json_str2.contains("import_easyeda_part"), "Mutating imports belong to kicad_edit only");
    assert!(!json_str2.contains("autoroute"), "Mutating tools belong to kicad_edit only");
    assert!(json_str2.contains("net2llm"), "Should expose net2llm tool");

    // 3. LinkedIn / Social prompt
    let p3 = "Draft a LinkedIn post about our new embodied AI robotic sensor milestone";
    let cats3 = filter_tools_by_prompt(p3);
    assert!(cats3.contains(&"marketing".to_string()), "Should detect marketing category");
    let tools3 = get_tools_for_categories(&cats3);
    let json_str3 = serde_json::to_string(&tools3).unwrap();
    assert!(json_str3.contains("li_status"), "Should expose li_status tool");
    assert!(json_str3.contains("li_publish_post"), "Should expose li_publish_post tool");

    // 4. Reverse Engineering / REA prompt
    let p4 = "Decompile this stripped binary with Ghidra and inspect functions";
    let cats4 = filter_tools_by_prompt(p4);
    assert!(cats4.contains(&"rea".to_string()), "Should detect rea category");
    let tools4 = get_tools_for_categories(&cats4);
    let json_str4 = serde_json::to_string(&tools4).unwrap();
    assert!(json_str4.contains("procedure_pseudo_code"), "Should expose procedure_pseudo_code tool");
    assert!(json_str4.contains("open_binary"), "Should expose open_binary tool");

    // 5. False Positive Guards (Attack boundary conditions)
    // 5a. Binary search algorithm must NOT trip REA
    let p_bs = "Implement binary search in Rust for a sorted array";
    let cats_bs = filter_tools_by_prompt(p_bs);
    assert_eq!(cats_bs, vec!["core".to_string()], "Binary search must not trip REA tools");

    // 5b. HTTP POST request must NOT trip LinkedIn
    let p_post = "Send an HTTP POST request to endpoint /api/v1/checkout";
    let cats_post = filter_tools_by_prompt(p_post);
    assert_eq!(cats_post, vec!["core".to_string()], "HTTP POST must not trip LinkedIn tools");

    // 5c. Shared memory concurrency must NOT trip LinkedIn
    let p_mem = "Share memory across threads using Arc<Mutex<State>>";
    let cats_mem = filter_tools_by_prompt(p_mem);
    assert_eq!(cats_mem, vec!["core".to_string()], "Shared memory must not trip LinkedIn tools");

    // 6. General / Core fallback prompt
    let p6 = "Hello, what is the status of the local hardware?";
    let cats6 = filter_tools_by_prompt(p6);
    assert_eq!(cats6, vec!["core".to_string()], "Should only have core category");
    let tools6 = get_tools_for_categories(&cats6);
    let json_str6 = serde_json::to_string(&tools6).unwrap();
    assert!(json_str6.contains("rdr_status"), "Should expose rdr_status");
    assert!(json_str6.contains("rdr_dispatch"), "Should expose rdr_dispatch");
    assert!(json_str6.contains("rdr_filter_tools"), "Should expose rdr_filter_tools");
    assert!(json_str6.contains("rdr_predict"), "Core must expose rdr_predict");
    assert!(json_str6.contains("rdr_preset"), "Core must expose rdr_preset");
    assert!(json_str6.contains("rdr_route"), "Core must expose rdr_route");
    // Shortlist needs an embedding backend that is not ported; do not advertise
    // a tool that can only return `unavailable`.
    assert!(!json_str6.contains("rdr_shortlist"), "Core must not advertise unavailable rdr_shortlist");
    assert!(!json_str6.contains("kicad_board_audit"), "Core should not expose KiCad tools");
    assert!(!json_str6.contains("rea_analyze_binary"), "Core should not expose REA tools");
}

#[tokio::test]
async fn test_mcp_gateway_lifecycle() {
    let (notif_tx, mut notif_rx) = mpsc::channel::<String>(16);
    let gateway = McpGateway::new_with_notifier(notif_tx);

    // 1. Initialize
    let init_line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0" }
        }
    }).to_string();

    let init_resp_str = gateway.handle_line(&init_line).await.expect("Expected response for initialize");
    let init_resp: serde_json::Value = serde_json::from_str(&init_resp_str).unwrap();
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "rdr-native-rust-mcp");

    // 2. Notification: initialized (no response expected)
    let notif_line = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    }).to_string();
    let notif_resp = gateway.handle_line(&notif_line).await;
    assert!(notif_resp.is_none(), "Notifications must return no response");

    // 3. Default tools/list -> should only return core tools (< 1k tokens, no bloat)
    let list_line = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    }).to_string();
    let list_resp_str = gateway.handle_line(&list_line).await.expect("Expected tools/list response");
    let list_resp: serde_json::Value = serde_json::from_str(&list_resp_str).unwrap();
    let tools = list_resp["result"]["tools"].as_array().expect("tools array");
    let tool_names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(tool_names.contains(&"rdr_status"), "Default must have rdr_status");
    assert!(tool_names.contains(&"rdr_dispatch"), "Default must have rdr_dispatch");
    assert!(tool_names.contains(&"rdr_predict"), "Default must have rdr_predict");
    assert!(tool_names.contains(&"rdr_preset"), "Default must have rdr_preset");
    assert!(!tool_names.contains(&"kicad_board_audit"), "Default should not include kicad tools");
    assert!(!tool_names.contains(&"rea_analyze_binary"), "Default should not include rea tools");

    // 4. tools/call: rdr_status
    let status_line = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "rdr_status",
            "arguments": {}
        }
    }).to_string();
    let status_resp_str = gateway.handle_line(&status_line).await.expect("Expected rdr_status response");
    let status_resp: serde_json::Value = serde_json::from_str(&status_resp_str).unwrap();
    assert_eq!(status_resp["id"], 3);
    assert!(status_resp["result"]["content"][0]["text"].as_str().unwrap().contains("Laya Unified MCP Gateway"));

    // 5. tools/call: rdr_preset ('guard' check used by opencode)
    let preset_line = json!({
        "jsonrpc": "2.0",
        "id": 30,
        "method": "tools/call",
        "params": {
            "name": "rdr_preset",
            "arguments": {
                "preset": "guard",
                "state": "diff --git a/foo.rs b/foo.rs"
            }
        }
    }).to_string();
    let preset_resp_str = gateway.handle_line(&preset_line).await.expect("Expected rdr_preset response");
    let preset_resp: serde_json::Value = serde_json::from_str(&preset_resp_str).unwrap();
    assert_eq!(preset_resp["id"], 30);
    let preset_text = preset_resp["result"]["content"][0]["text"].as_str().unwrap();
    // With no inference backend this must be an explicit error. It must never
    // fall back to a fabricated "allow" verdict.
    assert!(
        preset_text.contains("\"answers\"")
            || preset_resp["result"]["isError"].as_bool() == Some(true),
        "Preset must either run inference or fail explicitly: {preset_text}"
    );
    assert!(
        !preset_text.contains("\"action\":\"allow\""),
        "Preset fabricated an allow verdict without inference: {preset_text}"
    );

    // 6. tools/call: rdr_dispatch to gate to PCB tools
    let dispatch_line = json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "rdr_dispatch",
            "arguments": {
                "prompt": "Optimize PCB component placement and trace routing"
            }
        }
    }).to_string();
    let dispatch_resp_str = gateway.handle_line(&dispatch_line).await.expect("Expected rdr_dispatch response");
    let dispatch_resp: serde_json::Value = serde_json::from_str(&dispatch_resp_str).unwrap();
    assert_eq!(dispatch_resp["id"], 4);
    assert!(dispatch_resp["result"]["categories"].as_array().unwrap().iter().any(|c| c == "kicad"));

    // Verify list_changed notification was emitted on channel
    let notif_recv = notif_rx.try_recv().expect("Should emit listChanged notification");
    assert!(notif_recv.contains("notifications/tools/list_changed"));

    // 7. tools/list after PCB dispatch -> observe-only KiCad tools, no fabricated names
    let list_pcb_line = json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/list",
        "params": {}
    }).to_string();
    let list_pcb_resp_str = gateway.handle_line(&list_pcb_line).await.expect("Expected tools/list response");
    let list_pcb_resp: serde_json::Value = serde_json::from_str(&list_pcb_resp_str).unwrap();
    let pcb_tools = list_pcb_resp["result"]["tools"].as_array().expect("tools array");
    let pcb_tool_names: Vec<&str> = pcb_tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(pcb_tool_names.contains(&"run_drc"), "Must include observe-only KiCad tools after PCB dispatch");
    assert!(pcb_tool_names.contains(&"get_board_info"), "Must include observe-only KiCad tools after PCB dispatch");
    assert!(pcb_tool_names.contains(&"search_jlcpcb_parts"), "Must include the real JLCPCB part search");
    assert!(!pcb_tool_names.contains(&"kicad_board_audit"), "Fabricated kicad_board_audit must not be advertised");
    assert!(!pcb_tool_names.contains(&"autoroute"), "Mutating tools require the explicit kicad_edit category");

    // 8. tools/call: the deleted name must not produce a synthesized report
    // from either local dispatcher. (Downstream forwarding is exercised
    // separately; this pins that no local constant is returned.)
    let audit_args = json!({ "board_path": "/tmp/test.kicad_pcb" });
    let builtin_audit = gateway.call_builtin_tool_for_test("kicad_board_audit", &audit_args).await;
    assert!(
        builtin_audit.is_none(),
        "kicad_board_audit is fabricated again in dispatch_builtin_tool: {builtin_audit:?}"
    );
    let fallback_audit = gateway.call_fallback_tool_for_test("kicad_board_audit", &audit_args).await;
    assert!(
        fallback_audit.is_none(),
        "kicad_board_audit is fabricated again in dispatch_fallback_tool: {fallback_audit:?}"
    );

    // 8b. tools/call: net2llm execution
    let net2llm_line = json!({
        "jsonrpc": "2.0",
        "id": 61,
        "method": "tools/call",
        "params": {
            "name": "net2llm",
            "arguments": {
                "path": "/mnt/hdd_internal/Research/HospitalForRobots/PCBS_DIAS/tree/Placa"
            }
        }
    }).to_string();
    let net2llm_resp_str = gateway.handle_line(&net2llm_line).await.expect("Expected net2llm response");
    let net2llm_resp: serde_json::Value = serde_json::from_str(&net2llm_resp_str).unwrap();
    assert_eq!(net2llm_resp["id"], 61);
    assert!(net2llm_resp["result"]["content"][0]["text"].as_str().unwrap().contains("CIRCUIT NETLIST SCHEMATIC GRAPH"));

    // 9. Error handling: Unknown tool
    let bad_tool_line = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "non_existent_tool_12345",
            "arguments": {}
        }
    }).to_string();
    let bad_tool_resp_str = gateway.handle_line(&bad_tool_line).await.expect("Expected error response");
    let bad_tool_resp: serde_json::Value = serde_json::from_str(&bad_tool_resp_str).unwrap();
    assert_eq!(bad_tool_resp["error"]["code"], -32601);

    // 10. Error handling: Malformed JSON
    let bad_json_resp_str = gateway.handle_line("not-valid-json").await.expect("Expected parse error");
    let bad_json_resp: serde_json::Value = serde_json::from_str(&bad_json_resp_str).unwrap();
    assert_eq!(bad_json_resp["error"]["code"], -32700);
}

#[test]
fn test_prompt_benchmark_suite() {
    let bench_str = include_str!("mcp_prompt_benchmark.json");
    let bench_json: serde_json::Value = serde_json::from_str(bench_str).expect("Valid benchmark JSON");
    let cases = bench_json["test_cases"].as_array().expect("test_cases array");

    let mut passed = 0;
    for tc in cases {
        let id = tc["id"].as_str().unwrap();
        let prompt = tc["prompt"].as_str().unwrap();
        let expected_cats: Vec<String> = tc["expected_categories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_string())
            .collect();
        let expected_tools: Vec<&str> = tc["expected_tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        let forbidden_tools: Vec<&str> = tc["forbidden_tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();

        let mut actual_cats = filter_tools_by_prompt(prompt);
        actual_cats.sort();
        let mut expected_cats_sorted = expected_cats.clone();
        expected_cats_sorted.sort();
        assert_eq!(
            actual_cats, expected_cats_sorted,
            "[{id}] Category mismatch for prompt: '{prompt}'"
        );

        let tools_val = get_tools_for_categories(&actual_cats);
        let tools_arr = tools_val["tools"].as_array().expect("tools array");
        let tool_names: Vec<&str> = tools_arr
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();

        for exp_tool in expected_tools {
            assert!(
                tool_names.contains(&exp_tool),
                "[{id}] Missing expected tool '{exp_tool}' in tools list for prompt: '{prompt}'"
            );
        }

        for forb_tool in forbidden_tools {
            assert!(
                !tool_names.contains(&forb_tool),
                "[{id}] Forbidden tool '{forb_tool}' leaked into prompt tools for: '{prompt}'"
            );
        }

        passed += 1;
    }

    assert_eq!(passed, 35, "All 35 in-depth prompt benchmark cases should be tested");
}

