use std::fs;
use rdr_mcp::McpGateway;
use serde_json::json;

#[tokio::test]
async fn test_dynamic_registry_configuration_and_gating() {
    let tmp_dir = std::env::temp_dir().join(format!("rdr_reg_test_{}", std::process::id()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let config_file = tmp_dir.join("downstream_mcp.json");

    // Configure a dynamic 'colab' server and disable 'linkedin'
    let config_json = json!({
        "mcpServers": {
            "colab": {
                "command": "uvx",
                "args": ["git+https://github.com/googlecolab/colab-mcp"],
                "enabled": true,
                "manual_only": false,
                "keywords": ["colab", "google colab", "train data", "fine-tune"]
            },
            "linkedin": {
                "disabled": true
            },
            "secret_tool": {
                "command": "echo",
                "enabled": true,
                "manual_only": true,
                "keywords": ["secret"]
            }
        }
    });

    fs::write(&config_file, config_json.to_string()).unwrap();

    // Set config file path
    unsafe {
        std::env::set_var("LAYA_MCP_DOWNSTREAMS_FILE", config_file.to_str().unwrap());
        std::env::set_var("LAYA_MCP_PROFILE", "full");
        std::env::remove_var("LAYA_MCP_CATEGORIES");
    }

    let gateway = McpGateway::new();
    let processes = gateway.downstream_processes_for_test();

    // 1. Verify linkedin was disabled
    assert!(
        !processes.iter().any(|(id, _, _)| id == "linkedin"),
        "linkedin should have been disabled by config: {:?}",
        processes
    );

    // 2. Verify colab was loaded
    assert!(
        processes.iter().any(|(id, _, _)| id == "colab"),
        "colab should have been loaded by config: {:?}",
        processes
    );

    // 3. Verify keyword gating activates colab
    let cats = gateway.resolve_active_categories(Some("please train data using pyTorch")).await;
    assert!(
        cats.contains(&"colab".to_string()),
        "colab category should be triggered by keyword 'train data': {:?}",
        cats
    );

    // 4. Verify manual_only server is NOT activated by prompt keyword
    assert!(
        !cats.contains(&"secret_tool".to_string()),
        "manual_only server should never be triggered by prompt keywords: {:?}",
        cats
    );

    // Clean up
    unsafe {
        std::env::remove_var("LAYA_MCP_DOWNSTREAMS_FILE");
    }
    let _ = fs::remove_dir_all(tmp_dir);
}
