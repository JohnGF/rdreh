use crate::catalog::cloud::{CLOUD_WRAPPERS, cloud_tool_json};
use crate::catalog::device::status_tool_json;
use crate::catalog::hub::{HUB_WRAPPERS, hub_tool_json};
use crate::catalog::kicad::{KICAD_TOOLS, is_mutating_kicad_tool, kicad_tool_json};

/// Truncates `s` to at most `max_bytes`, on a UTF-8 boundary.
pub fn safe_head(s: &str, max_bytes: usize) -> &str {
    let idx = s.floor_char_boundary(max_bytes.min(s.len()));
    &s[..idx]
}

/// Determines relevant tool categories based on keywords in the prompt text.
pub fn filter_tools_by_prompt(prompt: &str) -> Vec<String> {
    let p = prompt.to_lowercase();
    let mut categories = vec!["core".to_string()];

    // Jules / DevOps / Deployment
    if p.contains("jules")
        || p.contains("deploy")
        || p.contains("github action")
        || p.contains("ci/cd")
        || p.contains("cicd")
        || p.contains("devops")
        || p.contains("pipeline")
        || (p.contains("workflow") && !p.contains("git workflow"))
    {
        categories.push("jules".to_string());
    }

    // KiCad / PCB / Hardware EDA / JLCPCB / Sensor Fab
    if p.contains("kicad")
        || p.contains("pcb")
        || p.contains("circuit")
        || p.contains("schematic")
        || p.contains("gerber")
        || p.contains("footprint")
        || p.contains("netlist")
        || p.contains("jlcpcb")
        || p.contains("lcsc")
        || p.contains("sensor fab")
        || p.contains("sensor_fab")
        || p.contains("silkscreen")
        || p.contains("capacitive pad")
        || p.contains("electrode")
        || (p.contains("drc") && !p.contains("drc_"))
        || (p.contains("board")
            && (p.contains("layout")
                || p.contains("trace")
                || p.contains("route")
                || p.contains("design")
                || p.contains("audit")))
    {
        categories.push("kicad".to_string());
    }

    // REA / Reverse Engineering / Binary Analysis
    let is_binary_algo =
        p.contains("binary search") || p.contains("binary tree") || p.contains("binary heap");
    let has_rea_word = p
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|w| w == "rea" || w == "rizin" || w == "asar" || w == "frida");
    let has_rea_term = has_rea_word
        || p.contains("reverse engineer")
        || p.contains("ghidra")
        || p.contains("decompile")
        || p.contains("disassembl")
        || p.contains("reversing")
        || p.contains("dwarf")
        || p.contains("elf header")
        || p.contains("stripped binary")
        || p.contains("binary analysis")
        || (p.contains("gdb")
            && (p.contains("hook")
                || p.contains("watchpoint")
                || p.contains("breakpoint")
                || p.contains("symbol")
                || p.contains("disassembl")
                || p.contains("trace")))
        || (p.contains("binary")
            && !is_binary_algo
            && (p.contains("inspect")
                || p.contains("analyze")
                || p.contains("target")
                || p.contains("executable")));

    if has_rea_term {
        categories.push("rea".to_string());
    }

    // LinkedIn / Social Media
    let is_http_post = p.contains("http post")
        || p.contains("post request")
        || p.contains("post/")
        || p.contains("post endpoint")
        || p.contains("post api");
    let is_post_process = p.contains("post-process")
        || p.contains("postprocess")
        || p.contains("post mortem")
        || p.contains("post-mortem");
    let is_share_mem = p.contains("share memory")
        || p.contains("shared memory")
        || p.contains("share pointer")
        || p.contains("share state");

    let has_marketing_term = p.contains("linkedin")
        || p.contains("marketing")
        || p.contains("campaign")
        || p.contains("social media")
        || p.contains("li-post")
        || (p.contains("draft post") && !is_http_post)
        || (p.contains("publish post") && !is_http_post)
        || ((p.contains("post")
            || p.contains("share")
            || p.contains("article")
            || p.contains("announcement"))
            && (p.contains("network")
                || p.contains("follower")
                || p.contains("audience")
                || p.contains("feed")
                || p.contains("social")
                || p.contains("connections")
                || p.contains("engagement"))
            && !is_http_post
            && !is_post_process
            && !is_share_mem);

    if has_marketing_term {
        categories.push("marketing".to_string());
    }

    // Cloud / Multi-cloud infra via the dotfiles wrappers (aws, gcloud, az, tofu, cf-dns, wrangler, cf-api)
    let has_cloud_term = p.contains("gcloud")
        || p.contains("google cloud")
        || p.contains("azure")
        || p.contains("opentofu")
        || p.contains("cloudflare")
        || p.contains("wrangler")
        || p.contains("worker")
        || p.contains("workers")
        || p.contains("pages deploy")
        || p.contains("purge cache")
        || p.contains("cache purge")
        || p.contains("terraform plan")
        || p.contains("terraform apply")
        || p.contains("tofu plan")
        || p.contains("tofu apply")
        || (p.contains("aws") && !p.contains("awsome"))
        || p.contains("s3 bucket")
        || p.contains("r2 bucket")
        || p.contains("gcs bucket")
        || p.contains("cloud run")
        || p.contains("cloud storage")
        || p.contains("ec2 instance")
        || p.contains("droplet")
        || p.contains("dns record")
        || p.contains("iam policy")
        || p.contains("infra");

    if has_cloud_term {
        categories.push("cloud".to_string());
    }

    // Hubs / Repositories via wrappers (hf, gh, ms)
    let has_hub_term = p.contains("huggingface")
        || p.contains("hugging face")
        || p.contains("hf upload")
        || p.contains("hf download")
        || p.contains("dataset upload")
        || p.contains("dataset repo")
        || p.contains("model repo")
        || p.contains("model weights")
        || p.contains("github repo")
        || p.contains("gh repo")
        || p.contains("gh pr")
        || p.contains("gh release")
        || p.contains("modelscope")
        || p.contains("model scope")
        || p.contains("ms download")
        || p.contains("ms upload")
        || p.contains("ms repo");

    if has_hub_term {
        categories.push("hub".to_string());
    }

    if p.contains("hyperframes") || p.contains("render_html_video") || p.contains("html video") {
        categories.push(crate::hyperframes::CATEGORY.to_string());
    }

    // Dynamic categories registered via downstream configuration
    let dynamic_cats = crate::registry::dynamic_prompt_categories(prompt);
    for cat in dynamic_cats {
        if !categories.contains(&cat) {
            categories.push(cat);
        }
    }

    categories
}

/// Logs route activation events to /tmp/rdr_mcp_routes.jsonl for observability ledger.
pub fn record_route_activation(source: &str, categories: &[String], prompt: Option<&str>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let clean_prompt = prompt.map(|p| safe_head(p, 80)).unwrap_or_default();

    let entry = serde_json::json!({
        "timestamp": now,
        "source": source,
        "categories": categories,
        "prompt": clean_prompt,
    });

    if let Ok(line) = serde_json::to_string(&entry) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/rdr_mcp_routes.jsonl")
        {
            use std::io::Write;
            let _ = writeln!(f, "{}", line);
        }
    }
}

/// Gate a downstream KiCad tool name against the active categories.
///
/// `kicad` alone is observe-only. Mutating tools require the explicit
/// `kicad_edit` category. Non-KiCad servers are unaffected by this check.
pub fn kicad_tool_allowed(name: &str, server_id: &str, categories: &[String]) -> bool {
    if !server_id.starts_with("kicad") {
        return true;
    }
    if categories.iter().any(|c| c == "kicad_edit") {
        return true;
    }
    !is_mutating_kicad_tool(name)
}

/// Maps tool category to available tool definitions for the MCP server.
pub fn get_tools_for_categories(categories: &[String]) -> serde_json::Value {
    let mut tools = vec![
        status_tool_json(),
        serde_json::json!({
            "name": "rdr_dispatch",
            "description": "Task-aware model dispatch and routing for target platforms: 'auto' | 'openrouter' | 'agy' | 'opencode' | 'claude'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "target": { "type": "string" },
                    "prefer_free": { "type": "boolean" }
                },
                "required": ["prompt"]
            }
        }),
        serde_json::json!({
            "name": "rdr_filter_tools",
            "description": "Add MCP tool categories for the active task, by prompt keywords or by name. Categories only accumulate (a changing tool list costs a full prompt-cache miss); pass reset to replace them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Active task description or keywords" },
                    "categories": { "type": "array", "items": { "type": "string" }, "description": "Explicit tool categories (core, kicad, kicad_edit, rea = reverse engineering / binary analysis / decompilation / Frida / GDB / adb, jules, marketing, cloud, hub, video, all). kicad is observe-only; mutating KiCad tools require kicad_edit to be requested explicitly." },
                    "reset": { "type": "boolean", "description": "Replace the active categories instead of adding to them" }
                }
            }
        }),
        serde_json::json!({
            "name": "rdr_predict",
            "description": "Answer typed questions (choice/score/noul) over any state in one forward pass.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "questions": { "type": "object", "description": "Map of question definitions" },
                    "state": { "type": "string", "description": "Context string or JSON state object" },
                    "model": { "type": "string", "description": "Optional model checkpoint override" }
                },
                "required": ["questions", "state"]
            }
        }),
        serde_json::json!({
            "name": "rdr_preset",
            "description": "Run a built-in workflow: 'guard' | 'moderation' | 'triage' | 'model_router' | 'openroute' | 'openrouter' | 'agy_route'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "preset": { "type": "string", "description": "Preset name (e.g. guard)" },
                    "state": { "type": "string", "description": "Input text or diff state" }
                },
                "required": ["preset", "state"]
            }
        }),
        serde_json::json!({
            "name": "rdr_route",
            "description": "Decide which laya checkpoint would answer without running a forward pass.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "questions": { "type": "object" },
                    "state": { "type": "string", "description": "Context string or state" }
                },
                "required": ["questions"]
            }
        }),
    ];

    if categories.contains(&"jules".to_string()) {
        tools.push(serde_json::json!({
            "name": "jules_list_sessions",
            "description": "List existing Jules coding sessions with their session IDs, descriptions, repositories, and completion statuses.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Maximum number of sessions to return (default 15)" }
                }
            }
        }));
        tools.push(serde_json::json!({
            "name": "jules_check_work",
            "description": "Check Jules work: inspect status, result summary, and full git diff/patch generated by a Jules coding session. If session_id is omitted, defaults to the latest completed Jules session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID (optional; defaults to the most recent Jules session)" },
                    "apply": { "type": "boolean", "description": "Whether to apply the patch directly to the local repository (default false)" }
                }
            }
        }));
        tools.push(serde_json::json!({
            "name": "jules_create_session",
            "description": "Assign a new coding or testing task to Jules in a remote VM.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Task description for Jules" },
                    "repo": { "type": "string", "description": "Target repository (e.g. 'JohnGF/etymologyAtlas')" }
                },
                "required": ["prompt"]
            }
        }));
        tools.push(serde_json::json!({
            "name": "jules_get_session",
            "description": "Get current status and execution log of a Jules workflow session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Session ID to query" }
                },
                "required": ["session_id"]
            }
        }));
    }

    if categories.contains(&"kicad".to_string()) {
        // Observe-only: read, inspect, diagnose, export-for-inspection.
        for entry in KICAD_TOOLS.iter().filter(|t| t.read_only) {
            tools.push(kicad_tool_json(entry));
        }
    }

    // Explicit opt-in only. Never implied by the `kicad` keyword and never part
    // of a default profile.
    if categories.contains(&"kicad_edit".to_string()) {
        for entry in KICAD_TOOLS.iter().filter(|t| !t.read_only) {
            tools.push(kicad_tool_json(entry));
        }
    }

    // Cloud wrappers. `cloud` is never implied by a default profile: a wrapper
    // runs a provider CLI against real infrastructure.
    if categories.contains(&"cloud".to_string()) {
        for entry in &CLOUD_WRAPPERS {
            tools.push(cloud_tool_json(entry));
        }
    }

    // Hub wrappers (hf, gh).
    if categories.contains(&"hub".to_string()) {
        for entry in &HUB_WRAPPERS {
            tools.push(hub_tool_json(entry));
        }
    }

    if categories.iter().any(|category| category == crate::hyperframes::CATEGORY) {
        tools.push(crate::hyperframes::tool_json());
    }

    if categories.contains(&"rea".to_string()) {
        tools.push(serde_json::json!({
            "name": "open_binary",
            "description": "Open a local executable, application bundle, archive, or database in REA for static/dynamic analysis.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }
        }));
        tools.push(serde_json::json!({
            "name": "binary_overview",
            "description": "Produce a high-level summary of the opened target binary including format, architecture, and security properties.",
            "inputSchema": { "type": "object", "properties": {} }
        }));
        tools.push(serde_json::json!({
            "name": "inspect_with_objdump",
            "description": "Inspect a local artifact with GNU objdump (file_headers, section_headers, symbols, disassemble).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "operation": { "type": "string", "enum": ["file_headers", "section_headers", "symbols", "disassemble"] }
                },
                "required": ["path", "operation"]
            }
        }));
        tools.push(serde_json::json!({
            "name": "get_navigation_context",
            "description": "Return the selected document, current address, and containing/current procedure in one provider-neutral result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "document": { "type": "string" }
                }
            }
        }));
        tools.push(serde_json::json!({
            "name": "inspect_address_context",
            "description": "Inspect one explicit reproducible address for its analyzed name, containing procedure, regular and inline comments, and matching bookmarks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "address": { "type": "string" },
                    "document": { "type": "string" }
                },
                "required": ["address"]
            }
        }));
        tools.push(serde_json::json!({
            "name": "procedure_pseudo_code",
            "description": "Decompile the function at the given address or name into C pseudocode via Ghidra provider.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "address": { "type": "string" },
                    "name": { "type": "string" }
                }
            }
        }));
        tools.push(serde_json::json!({
            "name": "start_gdb_session",
            "description": "Start an interactive GDB debugging session for dynamic binary analysis.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }
        }));
        tools.push(serde_json::json!({
            "name": "gdb_console",
            "description": "Execute a command in an active GDB session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" }
                },
                "required": ["command"]
            }
        }));
    }

    if categories.contains(&"marketing".to_string()) {
        tools.push(serde_json::json!({
            "name": "li_status",
            "description": "Verify LinkedIn OAuth credentials and API status.",
            "inputSchema": { "type": "object", "properties": {} }
        }));
        tools.push(serde_json::json!({
            "name": "li_draft_post",
            "description": "Build a LinkedIn post draft without publishing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }
        }));
        tools.push(serde_json::json!({
            "name": "li_publish_post",
            "description": "Publish a previously prepared LinkedIn post.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }
        }));
    }

    serde_json::json!({ "tools": tools })
}

/// Static map of known Laya MCP tool name to its gating category.
///
/// Built once from the existing category sets. `core` is inserted first so
/// tools that also appear in a domain set keep their core classification.
pub fn tool_category_map() -> &'static std::collections::HashMap<String, &'static str> {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    static INSTANCE: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        let mut map = HashMap::new();
        for category in ["core", "jules", "kicad", "kicad_edit", "cloud", "hub", "rea", "marketing", crate::hyperframes::CATEGORY] {
            let catalog = get_tools_for_categories(&[category.to_string()]);
            let Some(tools) = catalog.get("tools").and_then(|v| v.as_array()) else {
                continue;
            };
            for tool in tools {
                if let Some(name) = tool.get("name").and_then(|n| n.as_str()) {
                    map.entry(name.to_string()).or_insert(category);
                }
            }
        }
        map
    })
}
