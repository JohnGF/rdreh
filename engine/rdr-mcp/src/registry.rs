use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::downstream::{ChildMcpClient, ChildServerConfig};

pub const DEFAULT_CONFIG_FILE: &str = "downstream_mcp.json";

/// Configuration definition for an individual downstream MCP server.
/// Compatible with standard MCP JSON formats (Claude Desktop, OpenCode, Cursor, Zed).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct DynamicMcpServer {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub disabled: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub manual_only: Option<bool>,
    #[serde(default)]
    pub keywords: Option<Vec<String>>,
}

impl DynamicMcpServer {
    /// Server is considered active unless explicitly marked disabled or enabled == false.
    pub fn is_enabled(&self) -> bool {
        if let Some(false) = self.enabled {
            return false;
        }
        if let Some(true) = self.disabled {
            return false;
        }
        true
    }

    /// Whether this server should only be triggered manually (immune to prompt keyword matching).
    pub fn is_manual_only(&self) -> bool {
        self.manual_only.unwrap_or(false)
    }

    /// Category for grouping and gating. Defaults to the server identifier if not specified.
    pub fn resolved_category<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.category.as_deref().unwrap_or(fallback)
    }
}

/// Allows parsing from multiple common MCP configuration root wrappers:
/// - `{"mcpServers": { ... }}` (Claude Code, Cursor, Zed, AGY standard)
/// - `{"servers": { ... }}`
/// - `{ "server_a": { ... }, "server_b": { ... } }`
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum DownstreamConfigRoot {
    McpServersWrapper {
        #[serde(rename = "mcpServers")]
        mcp_servers: HashMap<String, DynamicMcpServer>,
    },
    ServersWrapper {
        servers: HashMap<String, DynamicMcpServer>,
    },
    Direct(HashMap<String, DynamicMcpServer>),
}

impl DownstreamConfigRoot {
    pub fn into_servers(self) -> HashMap<String, DynamicMcpServer> {
        match self {
            Self::McpServersWrapper { mcp_servers } => mcp_servers,
            Self::ServersWrapper { servers } => servers,
            Self::Direct(servers) => servers,
        }
    }
}

/// Default built-in downstream servers shipped with Laya.
pub fn builtin_downstream_servers() -> HashMap<String, DynamicMcpServer> {
    let mut map = HashMap::new();

    // 1. KiCad Server
    map.insert(
        "kicad".to_string(),
        DynamicMcpServer {
            command: "node".to_string(),
            args: vec!["/home/john/tools/KiCAD-MCP-Server/dist/index.js".to_string()],
            env: {
                let mut e = HashMap::new();
                e.insert(
                    "KICAD_PYTHON".to_string(),
                    "/home/john/tools/KiCAD-MCP-Server/.venv/bin/python".to_string(),
                );
                e
            },
            disabled: None,
            enabled: Some(true),
            category: Some("kicad".to_string()),
            manual_only: Some(false),
            keywords: None,
        },
    );

    // 2. KiCad JLCPCB
    map.insert(
        "kicad_jlcpcb".to_string(),
        DynamicMcpServer {
            command: "uv".to_string(),
            args: vec![
                "run".to_string(),
                "--with".to_string(),
                "mcp>=1.0.0,<2".to_string(),
                "/mnt/hdd_internal/Research/HospitalForRobots/PCBS_DIAS/jlcpcb_mcp.py".to_string(),
            ],
            env: HashMap::new(),
            disabled: None,
            enabled: Some(true),
            category: Some("kicad".to_string()),
            manual_only: Some(false),
            keywords: None,
        },
    );

    // 3. KiCad Sensor Fab
    map.insert(
        "kicad_sensor_fab".to_string(),
        DynamicMcpServer {
            command: "/home/john/tools/kicad-sensor-fab/.venv/bin/python".to_string(),
            args: vec!["/home/john/tools/kicad-sensor-fab/server.py".to_string()],
            env: {
                let mut e = HashMap::new();
                e.insert("PYTHONUNBUFFERED".to_string(), "1".to_string());
                e
            },
            disabled: None,
            enabled: Some(true),
            category: Some("kicad".to_string()),
            manual_only: Some(false),
            keywords: None,
        },
    );

    // 4. REA (Reverse Engineering Agent)
    map.insert(
        "rea".to_string(),
        DynamicMcpServer {
            command: "npx".to_string(),
            args: vec![
                "-y".to_string(),
                "--silent".to_string(),
                "rea-agents".to_string(),
                "mcp".to_string(),
            ],
            env: {
                let mut e = HashMap::new();
                e.insert("REA_MCP_INPUT_SCHEMA_PROFILE".to_string(), "compact".to_string());
                e
            },
            disabled: None,
            enabled: Some(true),
            category: Some("rea".to_string()),
            manual_only: Some(false),
            keywords: None,
        },
    );

    // 5. Jules MCP
    map.insert(
        "jules".to_string(),
        DynamicMcpServer {
            command: "npx".to_string(),
            args: vec!["-y".to_string(), "@google/jules-mcp".to_string()],
            env: {
                let mut e = HashMap::new();
                if let Ok(key) = std::env::var("JULES_API_KEY") {
                    e.insert("JULES_API_KEY".to_string(), key);
                }
                e
            },
            disabled: None,
            enabled: Some(true),
            category: Some("jules".to_string()),
            manual_only: Some(false),
            keywords: None,
        },
    );

    // 6. LinkedIn MCP
    map.insert(
        "linkedin".to_string(),
        DynamicMcpServer {
            command: "/home/john/tools/linkedin-mcp/run.sh".to_string(),
            args: vec![],
            env: HashMap::new(),
            disabled: None,
            enabled: Some(true),
            category: Some("marketing".to_string()),
            manual_only: Some(false),
            keywords: None,
        },
    );

    map
}

/// Resolves the downstream configuration file path if present on the system.
pub fn resolve_config_path() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("LAYA_MCP_DOWNSTREAMS_FILE") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(env_path) = std::env::var("LAYA_MCP_SERVERS_CONFIG") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Some(p);
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() {
        let candidate1 = PathBuf::from(&home).join(".config/laya/downstream_mcp.json");
        if candidate1.exists() {
            return Some(candidate1);
        }
        let candidate2 = PathBuf::from(&home).join(".config/laya/mcp_servers.json");
        if candidate2.exists() {
            return Some(candidate2);
        }
        let candidate3 = PathBuf::from(&home).join("dotfiles/config/agents/mcp_downstreams.json");
        if candidate3.exists() {
            return Some(candidate3);
        }
    }
    None
}

/// Loads configured downstream MCP servers, merging user-defined configs with built-in defaults.
pub fn load_configured_servers() -> HashMap<String, DynamicMcpServer> {
    let mut servers = builtin_downstream_servers();

    if let Some(path) = resolve_config_path() {
        match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<DownstreamConfigRoot>(&content) {
                Ok(root) => {
                    let user_servers = root.into_servers();
                    info!(
                        path = %path.display(),
                        count = user_servers.len(),
                        "Loaded downstream MCP configuration"
                    );
                    for (id, user_cfg) in user_servers {
                        if let Some(existing) = servers.get_mut(&id) {
                            if !user_cfg.command.is_empty() {
                                existing.command = user_cfg.command;
                            }
                            if !user_cfg.args.is_empty() {
                                existing.args = user_cfg.args;
                            }
                            for (k, v) in user_cfg.env {
                                existing.env.insert(k, v);
                            }
                            if user_cfg.disabled.is_some() {
                                existing.disabled = user_cfg.disabled;
                            }
                            if user_cfg.enabled.is_some() {
                                existing.enabled = user_cfg.enabled;
                            }
                            if user_cfg.category.is_some() {
                                existing.category = user_cfg.category;
                            }
                            if user_cfg.manual_only.is_some() {
                                existing.manual_only = user_cfg.manual_only;
                            }
                            if user_cfg.keywords.is_some() {
                                existing.keywords = user_cfg.keywords;
                            }
                        } else {
                            servers.insert(id, user_cfg);
                        }
                    }
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "Failed to parse downstream MCP config JSON");
                }
            },
            Err(e) => {
                warn!(path = %path.display(), error = %e, "Failed to read downstream MCP config file");
            }
        }
    }

    servers
}

/// Scans prompt text for keywords registered in active, non-manual downstream servers.
pub fn dynamic_prompt_categories(prompt: &str) -> Vec<String> {
    let p = prompt.to_lowercase();
    let servers = load_configured_servers();
    let mut categories = Vec::new();

    for (id, srv) in servers {
        if !srv.is_enabled() || srv.is_manual_only() {
            continue;
        }
        if let Some(keywords) = &srv.keywords {
            let matched = keywords.iter().any(|k| {
                let k_lower = k.to_lowercase();
                !k_lower.is_empty() && p.contains(&k_lower)
            });
            if matched {
                let cat = srv.resolved_category(&id).to_string();
                if !categories.contains(&cat) {
                    categories.push(cat);
                }
            }
        }
    }

    categories
}

/// Spawns/prepares downstream child clients for all enabled servers.
pub fn build_downstream_children() -> HashMap<String, Arc<ChildMcpClient>> {
    let servers = load_configured_servers();
    let mut downstream = HashMap::new();

    for (id, srv) in servers {
        if !srv.is_enabled() {
            info!(server = %id, "Downstream MCP server is disabled; skipping");
            continue;
        }
        if srv.command.is_empty() {
            warn!(server = %id, "Downstream MCP server has no command defined; skipping");
            continue;
        }
        let category = srv.resolved_category(&id).to_string();
        let env_vec: Vec<(String, String)> = srv.env.into_iter().collect();
        downstream.insert(
            id.clone(),
            Arc::new(ChildMcpClient::new(ChildServerConfig {
                id,
                category,
                command: srv.command,
                args: srv.args,
                env: env_vec,
            })),
        );
    }

    downstream
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mcpservers_wrapper() {
        let json = r#"{
            "mcpServers": {
                "colab": {
                    "command": "uvx",
                    "args": ["git+https://github.com/googlecolab/colab-mcp"],
                    "enabled": true,
                    "manual_only": true,
                    "keywords": ["colab", "train data"]
                },
                "disabled_srv": {
                    "command": "echo",
                    "disabled": true
                }
            }
        }"#;

        let root: DownstreamConfigRoot = serde_json::from_str(json).unwrap();
        let servers = root.into_servers();

        assert_eq!(servers.len(), 2);
        assert!(servers["colab"].is_enabled());
        assert!(servers["colab"].is_manual_only());
        assert_eq!(servers["colab"].resolved_category("colab"), "colab");
        assert!(!servers["disabled_srv"].is_enabled());
    }

    #[test]
    fn parse_servers_wrapper() {
        let json = r#"{
            "servers": {
                "custom": {
                    "command": "uv",
                    "args": ["run", "my_mcp.py"],
                    "enabled": false
                }
            }
        }"#;

        let root: DownstreamConfigRoot = serde_json::from_str(json).unwrap();
        let servers = root.into_servers();
        assert_eq!(servers.len(), 1);
        assert!(!servers["custom"].is_enabled());
    }

    #[test]
    fn parse_direct_map() {
        let json = r#"{
            "my_tool": {
                "command": "node",
                "args": ["server.js"],
                "category": "tools"
            }
        }"#;

        let root: DownstreamConfigRoot = serde_json::from_str(json).unwrap();
        let servers = root.into_servers();
        assert_eq!(servers.len(), 1);
        assert!(servers["my_tool"].is_enabled());
        assert_eq!(servers["my_tool"].resolved_category("my_tool"), "tools");
    }

    #[test]
    fn test_builtin_servers_default_present() {
        let builtins = builtin_downstream_servers();
        assert!(builtins.contains_key("kicad"));
        assert!(builtins.contains_key("rea"));
        assert!(builtins.contains_key("jules"));
        assert!(builtins.contains_key("linkedin"));
    }
}
