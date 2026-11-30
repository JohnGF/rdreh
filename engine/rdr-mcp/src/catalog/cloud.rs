//! Cloud wrapper catalog, ported from `laya/mcp/cloud.py`.
//!
//! Each entry names a dotfiles fish function that runs a provider CLI in an
//! ephemeral Podman container. This module is data plus pure command
//! construction: which wrapper exists, how a caller's argument string becomes
//! argv, and which environment variables must never reach the child. Spawning
//! lives in [`crate::cloud_runner`], gating in [`crate::gating`].
//!
//! Invariant: an advertised cloud tool always maps to a real wrapper. When the
//! wrapper (or fish) is missing, the runner returns an explicit `unavailable`
//! error instead of a success-shaped placeholder.

use serde_json::Value;

use super::NOT_A_SHELL_HINT;

/// Hard ceiling on a single wrapper invocation, matching Python.
pub const CLOUD_TIMEOUT_SECONDS: u64 = 180;

/// Never let a child inherit provider credentials: the wrapper must source
/// them from the tmpfs RAM disk itself.
pub const BLOCKED_ENV: [&str; 9] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "ARM_CLIENT_SECRET",
    "AZURE_CLIENT_SECRET",
    "CLOUDFLARE_API_TOKEN",
    "CF_API_TOKEN",
    "DIGITALOCEAN_TOKEN",
];

/// One wrappable cloud CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloudWrapper {
    /// Wrapper key, as used by `_run_wrapper`.
    pub name: &'static str,
    /// Fish function that does the work.
    pub fish_fn: &'static str,
    /// Advertised MCP tool name.
    pub tool: &'static str,
    /// The wrapper's own one-line description, as `WRAPPERS[name][1]`.
    pub description: &'static str,
    /// The advertised tool description: the wrapper sentence plus the matching
    /// usage hint, exactly as `@server.tool(description=...)` composes it.
    pub tool_description: &'static str,
    /// Subcommand used when the caller passes an empty argument string.
    pub default_subcommand: &'static str,
    /// True only for wrappers that cannot mutate state.
    pub read_only: bool,
}

/// The wrapper table, in the order Python declares it.
pub const CLOUD_WRAPPERS: [CloudWrapper; 8] = [
    CloudWrapper {
        name: "aws",
        fish_fn: "aws",
        tool: "cloud_aws",
        description: "AWS CLI in an ephemeral Podman container (s3, iam, ec2, sts, ...).",
        tool_description: "AWS CLI in an ephemeral Podman container (s3, iam, ec2, sts, ...). Pass CLI args as a single string, e.g. 's3 ls'. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "help",
        read_only: false,
    },
    CloudWrapper {
        name: "gcloud",
        fish_fn: "gcloud",
        tool: "cloud_gcloud",
        description: "Google Cloud CLI in an ephemeral Podman container (compute, storage, run, ...).",
        tool_description: "Google Cloud CLI in an ephemeral Podman container (compute, storage, run, ...). Pass CLI args as a single string, e.g. 'compute instances list'. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "help",
        read_only: false,
    },
    CloudWrapper {
        name: "az",
        fish_fn: "az",
        tool: "cloud_az",
        description: "Azure CLI in an ephemeral Podman container (group, vm, storage, ...).",
        tool_description: "Azure CLI in an ephemeral Podman container (group, vm, storage, ...). Pass args as a single string, e.g. 'group list'. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "help",
        read_only: false,
    },
    CloudWrapper {
        name: "tofu",
        fish_fn: "tf",
        tool: "cloud_tofu",
        description: "OpenTofu with the shared plugin cache. Run against dotfiles/infra/<cloud>.",
        tool_description: "OpenTofu with the shared plugin cache. Run against dotfiles/infra/<cloud>. Pass args as a single string, e.g. 'plan -chdir=/home/john/dotfiles/infra/aws'. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "version",
        read_only: false,
    },
    CloudWrapper {
        name: "cf-dns",
        fish_fn: "cf-dns",
        tool: "cloud_dns",
        description: "Cloudflare DNS wrapper (list/add/remove records).",
        tool_description: "Cloudflare DNS wrapper (list/add/remove records). Pass args as a single string, e.g. 'list example.com'. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "--help",
        read_only: false,
    },
    CloudWrapper {
        name: "wrangler",
        fish_fn: "wrangler",
        tool: "cloud_wrangler",
        description: "Cloudflare Wrangler CLI in an ephemeral Podman container (workers, pages, d1, kv, r2, ai, ...).",
        tool_description: "Cloudflare Wrangler CLI in an ephemeral Podman container (workers, pages, d1, kv, r2, ai, ...). Pass CLI args as a single string, e.g. 'whoami' or 'pages project list'. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "whoami",
        read_only: false,
    },
    CloudWrapper {
        name: "cf-api",
        fish_fn: "cf-api",
        tool: "cloud_cloudflare",
        description: "Cloudflare REST API v4 wrapper (zones, cache purge, WAF, SSL, rules, raw REST endpoints).",
        tool_description: "Cloudflare REST API v4 wrapper (zones, cache purge, WAF, SSL, rules, raw REST endpoints). Pass args as a single string, e.g. 'zones' or 'purge example.com' or 'get /zones/:zone_id/settings'. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "zones",
        read_only: false,
    },
    CloudWrapper {
        name: "cloud-status",
        fish_fn: "cloud-status",
        tool: "cloud_status",
        description: "Report which multi-cloud credentials and plugin caches are available.",
        tool_description: "Report the multi-cloud toolchain state: which of aws/gcloud/az/tofu are installed, whether the RAM-disk credential file is present, and whether each provider is authenticated. Call this before any other cloud tool. Runs through the host's dotfiles wrapper; credentials are sourced by the wrapper from the RAM disk and are never seen by this server.",
        default_subcommand: "",
        read_only: true,
    },
];

/// A wrapper invocation the child process cannot be trusted with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudArgError {
    /// The argument string carries a shell metacharacter.
    ShellMetacharacter(String),
    /// The wrapper name is not in [`CLOUD_WRAPPERS`].
    UnknownWrapper(String),
}

impl std::fmt::Display for CloudArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloudArgError::ShellMetacharacter(token) => write!(
                f,
                "refusing argument containing shell metacharacters: '{token}'. {NOT_A_SHELL_HINT}"
            ),
            CloudArgError::UnknownWrapper(name) => write!(f, "unknown cloud wrapper: {name}"),
        }
    }
}

impl std::error::Error for CloudArgError {}

const SHELL_METACHARACTERS: [char; 10] = [';', '|', '&', '$', '`', '\n', '>', '<', '(', ')'];

/// `_run_wrapper`'s argument handling: split on whitespace only, no shell
/// parsing, then reject any token containing a shell metacharacter.
pub fn parse_args(wrapper: &CloudWrapper, arg: &str) -> Result<Vec<String>, CloudArgError> {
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
            return Err(CloudArgError::ShellMetacharacter(token.clone()));
        }
    }
    Ok(argv)
}

/// Quote one token the way Python's `'%s'` with `'\\''` does, so fish parses it
/// as a literal argument.
pub fn quote_token(token: &str) -> String {
    format!("'{}'", token.replace('\'', "'\\''"))
}

/// The single fish command string: `func 'arg1' 'arg2'`.
pub fn fish_command(wrapper: &CloudWrapper, argv: &[String]) -> String {
    let quoted = argv
        .iter()
        .map(|token| quote_token(token))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{} {}", wrapper.fish_fn, quoted).trim().to_string()
}

/// Look up a wrapper by its key.
pub fn cloud_wrapper(name: &str) -> Option<&'static CloudWrapper> {
    CLOUD_WRAPPERS.iter().find(|wrapper| wrapper.name == name)
}

/// Look up a wrapper by its advertised tool name.
pub fn cloud_wrapper_for_tool(tool: &str) -> Option<&'static CloudWrapper> {
    CLOUD_WRAPPERS.iter().find(|wrapper| wrapper.tool == tool)
}

/// The environment for the wrapper child: everything except [`BLOCKED_ENV`],
/// with `PATH` defaulted so a login shell is not required.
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

/// Advertised tool metadata. The downstream wrapper owns the authoritative
/// argument handling, so the schema stays open; `readOnlyHint` is exact.
pub fn cloud_tool_json(entry: &CloudWrapper) -> Value {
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
    fn every_tool_name_is_unique_and_maps_back_to_a_wrapper() {
        let tools: BTreeSet<&str> = CLOUD_WRAPPERS.iter().map(|entry| entry.tool).collect();
        assert_eq!(tools.len(), CLOUD_WRAPPERS.len());
        for entry in &CLOUD_WRAPPERS {
            let found = cloud_wrapper_for_tool(entry.tool).expect("tool resolves");
            assert_eq!(found.name, entry.name);
            assert_eq!(cloud_wrapper(entry.name), Some(entry));
        }
        assert!(cloud_wrapper_for_tool("cloud_bogus").is_none());
    }

    #[test]
    fn every_advertised_tool_has_a_real_fish_function() {
        // The wrapper's `fish_fn` is what the runner invokes; a tool whose
        // function name is empty would advertise work nothing can do.
        for entry in &CLOUD_WRAPPERS {
            assert!(!entry.fish_fn.trim().is_empty(), "{}", entry.tool);
            assert!(!entry.description.trim().is_empty(), "{}", entry.tool);
        }
    }

    #[test]
    fn args_split_on_whitespace_and_default_to_the_subcommand() {
        let aws = cloud_wrapper("aws").expect("aws");
        assert_eq!(
            parse_args(aws, "  s3   ls ").expect("argv"),
            ["s3".to_string(), "ls".to_string()]
        );
        assert_eq!(parse_args(aws, "").expect("argv"), ["help".to_string()]);

        let status = cloud_wrapper("cloud-status").expect("status");
        assert!(parse_args(status, "").expect("argv").is_empty());
        assert_eq!(
            parse_args(status, " extra ").expect("argv"),
            ["extra".to_string()]
        );
    }

    #[test]
    fn shell_metacharacters_are_refused() {
        let aws = cloud_wrapper("aws").expect("aws");
        for arg in [
            "s3 ls; rm -rf /",
            "s3 ls | cat",
            "s3 ls $(whoami)",
            "s3 ls `id`",
            "s3 ls > /tmp/x",
            "s3 ls < /tmp/x",
            "s3 (ls)",
        ] {
            assert!(
                matches!(
                    parse_args(aws, arg),
                    Err(CloudArgError::ShellMetacharacter(_))
                ),
                "{arg} must be refused"
            );
        }
    }

    #[test]
    fn refusal_tells_the_model_to_stop_retrying() {
        let gcloud = cloud_wrapper("gcloud").expect("gcloud");
        for arg in [
            "compute ssh host --command 'cd /srv && ./run'",
            "compute ssh host --command 'cd /srv; ./run'",
        ] {
            let message = parse_args(gcloud, arg).expect_err("refused").to_string();
            assert!(message.contains("not a shell"), "{message}");
            assert!(message.contains("Do not retry"), "{message}");
        }
    }

    #[test]
    fn commands_quote_single_quotes() {
        let aws = cloud_wrapper("aws").expect("aws");
        let argv = parse_args(aws, "s3 cp 'a b'").expect("argv");
        // Python: `"'%s'" % token.replace("'", "'\\''")`.
        assert_eq!(fish_command(aws, &argv), r"aws 's3' 'cp' ''\''a' 'b'\'''");
        assert_eq!(fish_command(aws, &[]), "aws");
    }

    #[test]
    fn credentials_never_reach_the_child() {
        let base = vec![
            ("PATH".to_string(), "/custom/bin".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "secret".to_string()),
            ("CLOUDFLARE_API_TOKEN".to_string(), "token".to_string()),
            ("HOME".to_string(), "/home/john".to_string()),
        ];
        let env = child_env(&base);
        assert!(env.iter().all(|(key, _)| key != "AWS_SECRET_ACCESS_KEY"));
        assert!(env.iter().all(|(key, _)| key != "CLOUDFLARE_API_TOKEN"));
        assert_eq!(
            env.iter().find(|(key, _)| key == "PATH").unwrap().1,
            "/custom/bin"
        );
        assert!(env.iter().any(|(key, _)| key == "HOME"));
    }

    #[test]
    fn child_env_defaults_path_when_absent() {
        let env = child_env(&[]);
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].0, "PATH");
    }

    #[test]
    fn argument_free_wrappers_advertise_no_argument() {
        for entry in &CLOUD_WRAPPERS {
            let json = cloud_tool_json(entry);
            assert_eq!(json["name"], entry.tool);
            assert_eq!(json["annotations"]["readOnlyHint"], entry.read_only);
            if entry.default_subcommand.is_empty() {
                assert!(
                    json["inputSchema"]["properties"]
                        .as_object()
                        .unwrap()
                        .is_empty()
                );
            } else {
                assert!(json["inputSchema"]["properties"]["arg"].is_object());
            }
        }
    }

    #[test]
    fn only_the_status_tool_is_read_only() {
        assert!(cloud_wrapper("cloud-status").expect("status").read_only);
        assert!(!cloud_wrapper("aws").expect("aws").read_only);
        assert!(!cloud_wrapper("gcloud").expect("gcloud").read_only);
    }
}
