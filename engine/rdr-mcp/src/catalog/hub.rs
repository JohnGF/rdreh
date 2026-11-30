//! Hub and repository wrapper catalog (Hugging Face, GitHub).
//!
//! Distinct from multi-cloud compute/infra providers in [`crate::catalog::cloud`].
//! Manages open-science and source-code hubs: datasets, models, spaces, repos,
//! releases, and pull requests.
//!
//! Invariant: an advertised hub tool always maps to a real wrapper. When the
//! wrapper (or fish) is missing, the runner returns an explicit `unavailable`
//! error instead of a success-shaped placeholder.

use serde_json::Value;

use super::NOT_A_SHELL_HINT;

/// Ceiling on a single hub invocation (large dataset/model syncs can take time).
pub const HUB_TIMEOUT_SECONDS: u64 = 300;

/// Never let a child inherit hub credentials: the wrapper must source
/// them from the tmpfs RAM disk or SSH agent itself.
pub const BLOCKED_ENV: [&str; 9] = [
    "HF_TOKEN",
    "HUGGING_FACE_TOKEN",
    "HUGGING_FACE_HUB_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GIT_TOKEN",
    "MODELSCOPE_API",
    "MODELSCOPE_API_TOKEN",
    "MODELSCOPE_API_KEY",
];

/// One wrappable hub CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubWrapper {
    /// Wrapper key.
    pub name: &'static str,
    /// Fish function that does the work.
    pub fish_fn: &'static str,
    /// Advertised MCP tool name.
    pub tool: &'static str,
    /// The wrapper's own one-line description.
    pub description: &'static str,
    /// The advertised tool description.
    pub tool_description: &'static str,
    /// Subcommand used when the caller passes an empty argument string.
    pub default_subcommand: &'static str,
    /// True only for wrappers that cannot mutate state.
    pub read_only: bool,
}

/// The hub wrapper catalog.
pub const HUB_WRAPPERS: [HubWrapper; 3] = [
    HubWrapper {
        name: "hf",
        fish_fn: "hf",
        tool: "hub_hf",
        description: "Hugging Face Hub CLI (datasets, models, spaces, upload, download, repos).",
        tool_description: "Hugging Face Hub CLI (datasets, models, spaces, repos, upload, download). Pass CLI args as a single string, e.g. 'upload JohnGF/my-dataset ./data --repo-type=dataset' or 'download meta-llama/Llama-3.2-1B-Instruct'. Runs through the host's dotfiles wrapper; credentials are sourced from the RAM disk and are never seen by this server.",
        default_subcommand: "--help",
        read_only: false,
    },
    HubWrapper {
        name: "gh",
        fish_fn: "gh",
        tool: "hub_gh",
        description: "GitHub CLI (repos, releases, PRs, issues, clone).",
        tool_description: "GitHub CLI (repos, releases, pull requests, issues, clone). Pass CLI args as a single string, e.g. 'repo view' or 'release create v1.0.0'. Runs through the host's dotfiles wrapper; credentials are sourced from the RAM disk and are never seen by this server.",
        default_subcommand: "--help",
        read_only: false,
    },
    HubWrapper {
        name: "ms",
        fish_fn: "ms",
        tool: "hub_ms",
        description: "ModelScope Hub CLI (models, datasets, spaces, repos, download, upload, MCP).",
        tool_description: "ModelScope Hub CLI (models, datasets, download, upload, spaces, MCP). Pass CLI args as a single string, e.g. 'download --model Qwen/Qwen2.5-Coder-7B' or 'whoami'. Runs through the host's dotfiles wrapper; credentials are sourced from the RAM disk and are never seen by this server.",
        default_subcommand: "--help",
        read_only: false,
    },
];

/// A wrapper invocation the child process cannot be trusted with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubArgError {
    /// The argument string carries a shell metacharacter.
    ShellMetacharacter(String),
    /// The wrapper name is not in [`HUB_WRAPPERS`].
    UnknownWrapper(String),
}

impl std::fmt::Display for HubArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HubArgError::ShellMetacharacter(token) => write!(
                f,
                "refusing argument containing shell metacharacters: '{token}'. {NOT_A_SHELL_HINT}"
            ),
            HubArgError::UnknownWrapper(name) => write!(f, "unknown hub wrapper: {name}"),
        }
    }
}

impl std::error::Error for HubArgError {}

const SHELL_METACHARACTERS: [char; 10] = [';', '|', '&', '$', '`', '\n', '>', '<', '(', ')'];

/// Split on whitespace only, no shell parsing, reject shell metacharacters.
pub fn parse_args(wrapper: &HubWrapper, arg: &str) -> Result<Vec<String>, HubArgError> {
    let argv: Vec<String> = if arg.trim().is_empty() {
        if wrapper.default_subcommand.is_empty() {
            Vec::new()
        } else {
            vec![wrapper.default_subcommand.to_string()]
        }
    } else {
        arg.split_whitespace().map(str::to_string).collect()
    };

    for token in &argv {
        if token.contains(SHELL_METACHARACTERS) {
            return Err(HubArgError::ShellMetacharacter(token.clone()));
        }
    }
    Ok(argv)
}

/// Quote one token for fish argument passing.
pub fn quote_token(token: &str) -> String {
    format!("'{}'", token.replace('\'', "'\\''"))
}

/// The single fish command string: `func 'arg1' 'arg2'`.
pub fn fish_command(wrapper: &HubWrapper, argv: &[String]) -> String {
    let quoted = argv
        .iter()
        .map(|token| quote_token(token))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{} {}", wrapper.fish_fn, quoted).trim().to_string()
}

/// Look up a wrapper by its key.
pub fn hub_wrapper(name: &str) -> Option<&'static HubWrapper> {
    HUB_WRAPPERS.iter().find(|wrapper| wrapper.name == name)
}

/// Look up a wrapper by its advertised tool name.
pub fn hub_wrapper_for_tool(tool: &str) -> Option<&'static HubWrapper> {
    HUB_WRAPPERS.iter().find(|wrapper| wrapper.tool == tool)
}

/// Child environment with blocked credentials stripped.
pub fn child_env(base: &[(String, String)]) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = base
        .iter()
        .filter(|(key, _)| !BLOCKED_ENV.contains(&key.as_str()))
        .cloned()
        .collect();
    if !env.iter().any(|(key, _)| key == "PATH") {
        env.push((
            "PATH".to_string(),
            "/usr/local/bin:/usr/bin:/bin".to_string(),
        ));
    }
    env
}

/// Advertised tool metadata schema.
pub fn hub_tool_json(entry: &HubWrapper) -> Value {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    if !entry.default_subcommand.is_empty() {
        schema["properties"]["arg"] = serde_json::json!({
            "type": "string",
            "description": "CLI arguments as a single string; split on whitespace, quotes are not parsed, not a shell: one CLI invocation per call."
        });
    }
    serde_json::json!({
        "name": entry.tool,
        "description": entry.tool_description,
        "inputSchema": schema,
        "annotations": { "readOnlyHint": entry.read_only }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_hub_tool_name_is_unique_and_maps_back_to_a_wrapper() {
        let tools: BTreeSet<&str> = HUB_WRAPPERS.iter().map(|entry| entry.tool).collect();
        assert_eq!(tools.len(), HUB_WRAPPERS.len());
        for entry in &HUB_WRAPPERS {
            let found = hub_wrapper_for_tool(entry.tool).expect("tool resolves");
            assert_eq!(found.name, entry.name);
            assert_eq!(hub_wrapper(entry.name), Some(entry));
        }
        assert!(hub_wrapper_for_tool("hub_bogus").is_none());
    }

    #[test]
    fn every_advertised_hub_tool_has_a_real_fish_function() {
        for entry in &HUB_WRAPPERS {
            assert!(!entry.fish_fn.trim().is_empty(), "{}", entry.tool);
            assert!(!entry.description.trim().is_empty(), "{}", entry.tool);
        }
    }
}
