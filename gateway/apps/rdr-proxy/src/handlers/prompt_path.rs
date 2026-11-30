//! Per-client/per-workspace prompt handoff for MCP category rotation.
//!
//! A single `/tmp/rdr_active_prompt.txt` made concurrent clients fight over one
//! category set. The proxy writes a workspace-scoped file for OpenCode (which
//! sends `x-opencode-directory`) and client-scoped files for the others; the
//! MCP server started with `--client <name>` reads the matching file.

use axum::http::HeaderMap;
use std::path::PathBuf;

const PROMPT_DIR: &str = "/tmp/rdr_prompts";

pub(crate) fn workspace_prompt_path(dir: &str) -> PathBuf {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir));
    let key: String = canonical
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    PathBuf::from(PROMPT_DIR).join(format!("{key}.prompt"))
}

/// `<client>.prompt`, matching the MCP server's `--client` channel.
pub(crate) fn client_prompt_path(client: &str) -> PathBuf {
    PathBuf::from(PROMPT_DIR).join(format!("{client}.prompt"))
}

/// The name for a request that does not say which tool sent it.
const UNKNOWN_CLIENT: &str = "unknown";

/// Where to publish this request's prompt for the matching MCP server, or
/// `None` for an unidentified client: no MCP server reads its channel, and it
/// must not overwrite the channel of a tool that does.
pub(crate) fn prompt_channel(headers: &HeaderMap) -> Option<PathBuf> {
    if let Some(dir) = headers.get("x-opencode-directory").and_then(|v| v.to_str().ok()) {
        return Some(workspace_prompt_path(dir));
    }
    let client = client_name(headers);
    (client != UNKNOWN_CLIENT).then(|| client_prompt_path(&client))
}

/// Names the coding tool behind a request that carries no OpenCode headers.
///
/// An explicit `x-rdr-client` header wins. Otherwise, Claude Code identifies
/// itself as `claude-cli/…`, while pi on the Anthropic API uses the SDK's
/// default `Anthropic/JS …` user agent. Anything else is `unknown`.
pub(crate) fn client_name(headers: &HeaderMap) -> String {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    let explicit: String = get("x-rdr-client")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if !explicit.is_empty() {
        return explicit;
    }
    let ua = get("user-agent").unwrap_or_default();
    if ua.starts_with("claude-cli") || get("x-app") == Some("cli") {
        "claude".into()
    } else if ua.starts_with("Anthropic/") {
        "pi".into()
    } else {
        UNKNOWN_CLIENT.into()
    }
}

pub(crate) async fn write_prompt(path: PathBuf, prompt: String) {
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    match tokio::fs::write(&path, prompt).await {
        Ok(()) => tracing::debug!("MCP prompt channel updated: {}", path.display()),
        Err(e) => tracing::warn!("MCP prompt channel {} not written: {}", path.display(), e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn explicit_header_wins() {
        let h = headers(&[("x-rdr-client", "pi"), ("user-agent", "claude-cli/2.1.309 (external, cli)")]);
        assert_eq!(client_name(&h), "pi");
    }

    #[test]
    fn junk_explicit_header_falls_through() {
        let h = headers(&[("x-rdr-client", "../"), ("user-agent", "claude-cli/2.1.309")]);
        assert_eq!(client_name(&h), "claude");
    }

    #[test]
    fn user_agent_separates_claude_code_from_pi() {
        assert_eq!(client_name(&headers(&[("user-agent", "claude-cli/2.1.309 (external, cli)")])), "claude");
        assert_eq!(client_name(&headers(&[("user-agent", "Anthropic/JS 0.60.0")])), "pi");
        assert_eq!(client_name(&headers(&[("user-agent", "curl/8.10")])), "unknown");
    }

    /// 2026-11-05: an unidentified request overwrote `agy.prompt`, and Pi's own
    /// channel was never written because Pi was labelled `agy`.
    #[test]
    fn unidentified_clients_publish_no_prompt() {
        assert_eq!(prompt_channel(&headers(&[("user-agent", "curl/8.10")])), None);
        let pi = prompt_channel(&headers(&[("x-rdr-client", "pi")])).expect("channel");
        assert!(pi.ends_with("pi.prompt"), "{}", pi.display());
    }

    #[test]
    fn client_paths_match_the_mcp_channels() {
        assert_eq!(client_prompt_path("pi"), PathBuf::from("/tmp/rdr_prompts/pi.prompt"));
    }
}
